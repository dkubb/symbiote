use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    AuditMode, DiagnosticSeverity, crate_name_from_path, discover_scan_targets, evaluate_gate,
    format_report, parse_mode, parse_short_report, resolve_ast_grep_bin, run, run_with, summarize,
};

static AUDIT_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_AUDIT_TEMP_ATTEMPTS: usize = 64;

struct TempAuditDir {
    path: PathBuf,
}

impl TempAuditDir {
    fn new() -> io::Result<Self> {
        Self::create_in(&std::env::temp_dir(), &AUDIT_TEMP_COUNTER, MAX_AUDIT_TEMP_ATTEMPTS)
    }

    fn create_in(base: &Path, counter: &AtomicU64, max_attempts: usize) -> io::Result<Self> {
        let pid = std::process::id();
        for _ in 0..max_attempts {
            let seq = counter.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-primitive-audit-{pid}-{seq}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "failed to create exclusive primitive-audit temp dir under `{}` after {max_attempts} attempts",
                base.display()
            ),
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempAuditDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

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
    assert_eq!(override_bin, Ok(PathBuf::from("/custom/bin/ast-grep")));

    let tmp = TempAuditDir::new();
    assert!(tmp.is_ok());
    let Ok(tmp) = tmp else {
        return;
    };
    let tmp_dir = tmp.path();

    let sg_path = tmp_dir.join("sg");
    assert!(fs::write(&sg_path, b"").is_ok());
    let path_val = OsString::from(tmp_dir.as_os_str());
    assert_eq!(resolve_ast_grep_bin(Some("   "), Some(&path_val)), Ok(sg_path));

    let ast_grep_path = tmp_dir.join("ast-grep");
    assert!(fs::write(&ast_grep_path, b"").is_ok());
    assert_eq!(resolve_ast_grep_bin(None, Some(&path_val)), Ok(ast_grep_path));

    let empty_path = OsString::from("");
    assert!(resolve_ast_grep_bin(None, Some(&empty_path)).is_err());
    assert!(resolve_ast_grep_bin(None, None).is_err());
}

#[test]
fn temp_audit_dir_preserves_preexisting_marker_on_collision_and_early_error() {
    let sandbox = TempAuditDir::new();
    assert!(sandbox.is_ok());
    let Ok(sandbox) = sandbox else {
        return;
    };
    let pid = std::process::id();
    let colliding = sandbox.path().join(format!("symbiote-primitive-audit-{pid}-0"));
    let marker = colliding.join("preexisting");
    assert!(fs::create_dir(&colliding).is_ok());
    assert!(fs::write(&marker, b"earlier run").is_ok());

    // 1. Early-error startup (exhausted retry budget): Drop is never armed.
    assert!(TempAuditDir::create_in(sandbox.path(), &AtomicU64::new(0), 1).is_err());
    assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("earlier run"));

    // 2. Normal completion: skips colliding candidate, removes owned dir only.
    let owned = TempAuditDir::create_in(sandbox.path(), &AtomicU64::new(0), 4);
    assert!(owned.is_ok());
    if let Ok(dir) = owned {
        let owned_path = dir.path().to_path_buf();
        assert_ne!(owned_path, colliding);
        let sg = owned_path.join("sg");
        assert!(fs::write(&sg, b"").is_ok());
        let path_val = OsString::from(owned_path.as_os_str());
        assert_eq!(resolve_ast_grep_bin(None, Some(&path_val)), Ok(sg));
        drop(dir);
        assert!(!owned_path.exists());
    }
    assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("earlier run"));

    // 3. Early-error exit after exclusive creation (empty dir fails resolution):
    let owned_err = TempAuditDir::create_in(sandbox.path(), &AtomicU64::new(0), 4);
    assert!(owned_err.is_ok());
    if let Ok(dir) = owned_err {
        let err_path = dir.path().to_path_buf();
        let path_val = OsString::from(err_path.as_os_str());
        assert!(resolve_ast_grep_bin(None, Some(&path_val)).is_err());
        drop(dir);
        assert!(!err_path.exists());
    }
    assert_eq!(fs::read_to_string(&marker).ok().as_deref(), Some("earlier run"));
}

#[test]
fn extracts_crate_and_app_names_from_relative_paths() {
    assert_eq!(crate_name_from_path("crates/symbiote-kernel/src/protocol.rs"), "symbiote-kernel");
    assert_eq!(crate_name_from_path("./apps/symbiote/src/cli.rs"), "symbiote");
    assert_eq!(crate_name_from_path("xtask/src/main.rs"), "xtask");
    assert_eq!(crate_name_from_path("./xtask/src/verify_checks/architecture.rs"), "xtask");
    assert_eq!(crate_name_from_path("crates/"), "crates");
    assert_eq!(crate_name_from_path("apps/"), "apps");
    assert_eq!(crate_name_from_path("scripts/tool.sh"), "scripts");
    assert_eq!(crate_name_from_path(""), "unknown");
}

#[test]
fn discovers_crates_apps_and_xtask_src_excluding_xtask_tests_and_target() {
    let tmp = TempAuditDir::new();
    assert!(tmp.is_ok());
    let Ok(tmp) = tmp else {
        return;
    };
    assert!(discover_scan_targets(tmp.path()).is_err());

    assert!(fs::create_dir_all(tmp.path().join("xtask/tests")).is_ok());
    assert!(fs::create_dir_all(tmp.path().join("xtask/target")).is_ok());
    assert!(discover_scan_targets(tmp.path()).is_err());

    assert!(fs::create_dir_all(tmp.path().join("xtask/src")).is_ok());
    assert_eq!(discover_scan_targets(tmp.path()), Ok(vec!["xtask/src"]));

    assert!(fs::create_dir_all(tmp.path().join("crates")).is_ok());
    assert!(fs::create_dir_all(tmp.path().join("apps")).is_ok());
    assert_eq!(discover_scan_targets(tmp.path()), Ok(vec!["crates", "apps", "xtask/src"]));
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
        assert_eq!(findings[0].line.as_u32(), 63);
        assert_eq!(findings[0].severity, DiagnosticSeverity::Warning);
        assert_eq!(findings[2].file, "crates/symbiote-adapter-llm/src/config.rs");
        assert_eq!(findings[2].severity, DiagnosticSeverity::Error);
        assert_eq!(findings[2].crate_name(), "symbiote-adapter-llm");

        let summary = summarize(&findings);
        assert_eq!(summary.total, 3);
        assert_eq!(summary.by_severity.get(&DiagnosticSeverity::Error), Some(&1));
        assert_eq!(summary.by_severity.get(&DiagnosticSeverity::Warning), Some(&2));
        let bool_rule = crate::domain::AuditRuleId::try_new("pub-fn-bool-param".to_owned());
        let secret_rule = crate::domain::AuditRuleId::try_new("secret-field-unredacted".to_owned());
        assert!(bool_rule.is_ok() && secret_rule.is_ok());
        if let (Ok(bool_rule), Ok(secret_rule)) = (bool_rule, secret_rule) {
            assert_eq!(summary.by_rule.get(&bool_rule), Some(&2));
            assert_eq!(summary.by_rule.get(&secret_rule), Some(&1));
        }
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
    let empty_report = format_report(&empty_summary, &[], AuditMode::Report);
    assert!(empty_report.contains("0 findings (0 errors, 0 warnings)"));
    assert!(!empty_report.contains("Findings by rule:"));
    assert!(!empty_report.contains("Findings by crate:"));
    assert!(!empty_report.contains("Diagnostics:"));

    // Blank lines are ignored and ties sort deterministically by column then rule_id.
    let tie_sample = concat!(
        "\n   \n",
        "crates/a/src/lib.rs:10:5: warning[rule-b]: second\n",
        "crates/a/src/lib.rs:10:5: warning[rule-a]: first\n",
        "crates/a/src/lib.rs:10:2: info[rule-c]: earlier col\n",
    );
    let tied = parse_short_report(tie_sample);
    assert!(tied.is_ok());
    if let Ok(findings) = tied {
        assert_eq!(findings.len(), 3);
        assert_eq!(findings[0].column.as_u32(), 2);
        assert_eq!(findings[1].rule_id.as_str(), "rule-a");
        assert_eq!(findings[2].rule_id.as_str(), "rule-b");
    }

    assert!(parse_short_report("malformed line without colon").is_err());
    assert!(parse_short_report("file.rs:notanumber:1: warning[id]: msg").is_err());
    assert!(parse_short_report("file.rs:0:1: warning[id]: msg").is_err());
    assert!(parse_short_report("file.rs:10000001:1: warning[id]: msg").is_err());
    assert!(parse_short_report("file.rs:1:0: warning[id]: msg").is_err());
    assert!(parse_short_report("file.rs:1:1000001: warning[id]: msg").is_err());
    assert!(parse_short_report("file.rs:1:1: warning[bad rule]: msg").is_err());
    assert!(parse_short_report("file.rs:1:2: unknown[id]: msg").is_err());
    // Non-ASCII digits must not match ASCII `[0-9]+` line/column capture groups.
    assert!(parse_short_report("file.rs:\u{0661}:2: warning[id]: msg").is_err());

    // Public `run` validates CLI flags before touching config or PATH.
    assert!(run(Path::new("."), &["--unknown".to_owned()]).is_err());

    // Windows drive-letter colons and diagnostic-like text inside messages parse cleanly.
    let edge = "C:\\repo\\crates\\symbiote-kernel\\src\\lib.rs:10:5: warning[rule-a]: see other.rs:20:3: error[rule-b]: nested\n";
    let parsed_edge = parse_short_report(edge);
    assert!(parsed_edge.is_ok());
    if let Ok(findings) = parsed_edge {
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].file, "C:\\repo\\crates\\symbiote-kernel\\src\\lib.rs");
        assert_eq!(findings[0].line.as_u32(), 10);
        assert_eq!(findings[0].column.as_u32(), 5);
        assert_eq!(findings[0].message, "see other.rs:20:3: error[rule-b]: nested");
    }
}

struct FailingAuditWriter;

impl io::Write for FailingAuditWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::other("simulated write failure"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
fn write_exec_script(path: &Path, body: &str) -> Result<(), String> {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 0755 \"$1\"", "_"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn script writer: {err}"))?;
    {
        let mut stdin = child.stdin.take().ok_or("missing stdin")?;
        stdin.write_all(body.as_bytes()).map_err(|err| err.to_string())?;
    }
    let status = child.wait().map_err(|err| err.to_string())?;
    if !status.success() {
        return Err(format!("script writer exited with {status}"));
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn run_with_executes_fake_ast_grep_and_handles_all_config_and_exit_paths() -> Result<(), String> {
    let dir = TempAuditDir::new().map_err(|e| e.to_string())?;
    let repo = dir.path();
    let mut out = Vec::new();

    // Missing config and rules files fail closed.
    let no_cfg = run_with(repo, &[], None, None, &mut out);
    assert!(no_cfg.as_ref().is_err_and(|m| m.contains("missing ast-grep config")));

    fs::write(repo.join("sgconfig.yml"), "ruleDirs: [rules]\n").map_err(|e| e.to_string())?;
    let no_rules = run_with(repo, &[], None, None, &mut out);
    assert!(no_rules.as_ref().is_err_and(|m| m.contains("missing ast-grep rules")));

    fs::create_dir_all(repo.join("rules/ast-grep")).map_err(|e| e.to_string())?;
    fs::write(repo.join("rules/ast-grep/primitive-obsession.yml"), "id: test\n")
        .map_err(|e| e.to_string())?;

    // Missing binary fails closed.
    let no_bin = run_with(repo, &[], None, None, &mut out);
    assert!(no_bin.as_ref().is_err_and(|m| m.contains("could not find `ast-grep`")));

    // Missing scan targets fails closed.
    let no_targets = run_with(repo, &[], Some("/nonexistent/bin"), None, &mut out);
    assert!(no_targets.as_ref().is_err_and(|m| m.contains("none of `crates/`")));

    fs::create_dir_all(repo.join("xtask/src")).map_err(|e| e.to_string())?;

    // Spawn failure.
    let spawn_err = run_with(repo, &[], Some("/nonexistent/symbiote-missing-sg"), None, &mut out);
    assert!(spawn_err.as_ref().is_err_and(|m| m.contains("failed to execute")));

    // Clean exit 0 with 0 findings passes both report and strict modes.
    let ok_bin = repo.join("sg-ok");
    write_exec_script(&ok_bin, "#!/bin/sh\nexit 0\n")?;
    let ok_str = ok_bin.to_str().ok_or("utf8")?;
    assert_eq!(run_with(repo, &["--strict".to_owned()], Some(ok_str), None, &mut out), Ok(()));
    assert!(String::from_utf8_lossy(&out).contains("0 findings"));

    // Writer failure propagates cleanly.
    let write_err = run_with(repo, &[], Some(ok_str), None, &mut FailingAuditWriter);
    assert!(write_err.as_ref().is_err_and(|m| m.contains("failed to write primitive-audit")));

    // Exit 1 with parsed error findings is treated as normal findings output.
    let err_findings_bin = repo.join("sg-findings");
    write_exec_script(
        &err_findings_bin,
        "#!/bin/sh\nprintf 'xtask/src/a.rs:1:1: error[rule-a]: boom\\n'\nexit 1\n",
    )?;
    let findings_str = err_findings_bin.to_str().ok_or("utf8")?;
    out.clear();
    assert_eq!(run_with(repo, &[], Some(findings_str), None, &mut out), Ok(()));
    assert!(String::from_utf8_lossy(&out).contains("1 findings (1 errors, 0 warnings)"));
    let strict_err = run_with(repo, &["--strict".to_owned()], Some(findings_str), None, &mut out);
    assert!(strict_err.as_ref().is_err_and(|m| m.contains("failed with 1 finding(s)")));

    // Unrecognized diagnostic line fails closed.
    let bad_out_bin = repo.join("sg-bad-out");
    write_exec_script(&bad_out_bin, "#!/bin/sh\nprintf 'not a diagnostic\\n'\nexit 0\n")?;
    let parse_err = run_with(repo, &[], Some(bad_out_bin.to_str().ok_or("utf8")?), None, &mut out);
    assert!(parse_err.as_ref().is_err_and(|m| m.contains("unrecognized ast-grep diagnostic")));

    // Exit 1 with empty findings and stderr detail fails closed with stderr text.
    let fail_stderr_bin = repo.join("sg-fail-stderr");
    write_exec_script(&fail_stderr_bin, "#!/bin/sh\nprintf 'invalid config\\n' >&2\nexit 1\n")?;
    let stderr_err =
        run_with(repo, &[], Some(fail_stderr_bin.to_str().ok_or("utf8")?), None, &mut out);
    assert!(stderr_err.as_ref().is_err_and(|m| m.contains("invalid config")));

    // Exit 2 with empty stderr fails closed with "no stderr output".
    let fail_silent_bin = repo.join("sg-fail-silent");
    write_exec_script(&fail_silent_bin, "#!/bin/sh\nexit 2\n")?;
    let silent_err =
        run_with(repo, &[], Some(fail_silent_bin.to_str().ok_or("utf8")?), None, &mut out);
    assert!(silent_err.as_ref().is_err_and(|m| m.contains("no stderr output")));

    Ok(())
}
