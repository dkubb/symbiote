use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    AuditMode, DiagnosticSeverity, crate_name_from_path, discover_scan_targets, evaluate_gate,
    format_report, parse_mode, parse_short_line, parse_short_report, resolve_ast_grep_bin, run,
    run_with, summarize,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new(label: &str) -> Result<Self, String> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-prop-pa-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(format!("create_dir failed: {err}")),
            }
        }
        Err("exhausted temp dir attempts".to_owned())
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> Result<PathBuf, String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| format!("create_dir_all failed: {err}"))?;
        }
        fs::write(&target, bytes).map_err(|err| format!("write failed: {err}"))?;
        Ok(target)
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

struct FailingWriter;

impl io::Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::other("simulated write failure"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

proptest! {
    #[test]
    fn parse_mode_and_crate_name_from_path_classify_inputs_deterministically(
        pkg in "[a-z][a-z0-9-]{1,10}",
        bad_arg in "--[a-z]{3,8}",
    ) {
        prop_assume!(bad_arg != "--strict");
        prop_assert_eq!(parse_mode(&[]), Ok(AuditMode::Report));
        prop_assert_eq!(parse_mode(&["--strict".to_owned()]), Ok(AuditMode::Strict));
        prop_assert!(parse_mode(std::slice::from_ref(&bad_arg)).is_err());
        prop_assert!(parse_mode(&["--strict".to_owned(), bad_arg]).is_err());

        let crate_p = format!("./crates/{pkg}/src/lib.rs");
        let app_p = format!("apps\\{pkg}\\src\\main.rs");
        let other_p = format!("{pkg}/file.rs");
        prop_assert_eq!(crate_name_from_path(&crate_p), pkg.as_str());
        prop_assert_eq!(crate_name_from_path(&app_p), pkg.as_str());
        prop_assert_eq!(crate_name_from_path("xtask/src/main.rs"), "xtask");
        prop_assert_eq!(crate_name_from_path("crates/"), "crates");
        prop_assert_eq!(crate_name_from_path("apps/"), "apps");
        prop_assert_eq!(crate_name_from_path(&other_p), pkg.as_str());
        prop_assert_eq!(crate_name_from_path(""), "unknown");
        prop_assert_eq!(crate_name_from_path("/abs/path.rs"), "unknown");
    }

    #[test]
    fn parse_short_report_sorts_findings_and_summarizes_counts_accurately(
        crate_a in "symbiote-[a-z]{2,6}",
        rule_a in "[a-z]{2,6}-rule",
        rule_b in "[a-z]{2,6}-rule",
        line_a in 1u32..500,
        line_b in 1u32..500,
        col_a in 1u32..200,
        col_b in 1u32..200,
        sev_idx in 0usize..4,
    ) {
        let sev = DiagnosticSeverity::members()[sev_idx];
        let file = format!("crates/{crate_a}/src/lib.rs");
        let l1 = format!("{file}:{line_a}:{col_a}: {}[{rule_a}]: msg1", sev.as_str());
        let l2 = format!("{file}:{line_b}:{col_b}: error[{rule_b}]: msg2");
        let l3 = format!("{file}:{line_a}:{col_a}: warning[{rule_b}]: msg3");
        let stdout = format!("\n{l2}\n\n{l1}\n{l3}\n");

        let parsed = parse_short_report(&stdout);
        prop_assert!(parsed.is_ok());
        if let Ok(findings) = parsed {
            prop_assert_eq!(findings.len(), 3);
            for finding in &findings {
                prop_assert_eq!(finding.crate_name(), crate_a.as_str());
            }
            let summary = summarize(&findings);
            prop_assert_eq!(summary.total, 3);
            let sum_sev: usize = summary.by_severity.values().sum();
            let sum_rule: usize = summary.by_rule.values().sum();
            let sum_crate: usize = summary.by_crate.values().sum();
            prop_assert_eq!(sum_sev, 3);
            prop_assert_eq!(sum_rule, 3);
            prop_assert_eq!(sum_crate, 3);

            prop_assert!(evaluate_gate(&summary, AuditMode::Report).is_ok());
            prop_assert!(evaluate_gate(&summary, AuditMode::Strict).is_err());

            let report = format_report(&summary, &findings, AuditMode::Report);
            prop_assert!(report.contains("Findings by rule:"));
            prop_assert!(report.contains("Findings by crate:"));
            prop_assert!(report.contains("Diagnostics:"));
        }

        // Empty report passes both Report and Strict modes and omits sections.
        let empty = parse_short_report("\n   \n");
        prop_assert!(empty.is_ok());
        if let Ok(empty_findings) = empty {
            let summary = summarize(&empty_findings);
            prop_assert!(evaluate_gate(&summary, AuditMode::Report).is_ok());
            prop_assert!(evaluate_gate(&summary, AuditMode::Strict).is_ok());
            let empty_report = format_report(&summary, &empty_findings, AuditMode::Strict);
            prop_assert!(!empty_report.contains("Diagnostics:"));
        }

        // Malformed diagnostic lines fail closed across every validation boundary.
        for bad in [
            "not a diagnostic line",
            "crates/a/lib.rs:0:1: error[r]: zero line",
            "crates/a/lib.rs:10000001:1: error[r]: line too big",
            "crates/a/lib.rs:1:0: error[r]: zero col",
            "crates/a/lib.rs:1:1000001: error[r]: col too big",
            "crates/a/lib.rs:1:1: error[bad rule!]: invalid rule id",
            "crates/a/lib.rs:1:1: fatal[r]: unknown severity",
        ] {
            let err_line = parse_short_line(bad);
            prop_assert!(err_line.is_err());
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn resolve_ast_grep_bin_discover_targets_and_run_with_enforce_fail_closed_gates(
        pkg in "symbiote-[a-z]{2,6}",
        line_no in 1u32..50,
    ) {
        let dir = PropTempDir::new("runner").map_err(TestCaseError::fail)?;

        // Public `run` entrypoint rejects invalid args immediately.
        let bad_run = run(&dir.path, &["--invalid".to_owned()]);
        prop_assert!(bad_run.is_err());

        // `resolve_ast_grep_bin`: explicit override, blank override falling through to PATH,
        // `sg` fallback, `ast-grep` match, and absent binary error.
        let custom_bin = resolve_ast_grep_bin(Some("  /usr/local/bin/ast-grep  "), None);
        prop_assert_eq!(custom_bin, Ok(PathBuf::from("/usr/local/bin/ast-grep")));
        prop_assert!(resolve_ast_grep_bin(Some("   "), None).is_err());

        let bin_dir_a = dir.path.join("bin_a");
        let bin_dir_b = dir.path.join("bin_b");
        dir.write("bin_b/sg", b"#!/bin/sh\n").map_err(TestCaseError::fail)?;
        let path_val: OsString = std::env::join_paths([&bin_dir_a, &bin_dir_b])
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let found_sg = resolve_ast_grep_bin(Some(""), Some(path_val.as_os_str()));
        prop_assert_eq!(found_sg, Ok(bin_dir_b.join("sg")));

        dir.write("bin_a/ast-grep", b"#!/bin/sh\n").map_err(TestCaseError::fail)?;
        let found_ag = resolve_ast_grep_bin(None, Some(path_val.as_os_str()));
        prop_assert_eq!(found_ag, Ok(bin_dir_a.join("ast-grep")));

        // `discover_scan_targets`: fails when empty, discovers existing dirs.
        let empty_repo = dir.path.join("empty_repo");
        fs::create_dir_all(&empty_repo).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(discover_scan_targets(&empty_repo).is_err());

        // `run_with` progressive preconditions: invalid args, missing sgconfig, missing rules,
        // missing binary, missing scan targets, unspawnable binary.
        let repo = dir.path.join("repo");
        fs::create_dir_all(&repo).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let mut buf = Vec::new();
        prop_assert!(run_with(&repo, &["--bad".to_owned()], None, None, &mut buf).is_err());
        prop_assert!(run_with(&repo, &[], None, None, &mut buf).is_err());
        dir.write("repo/sgconfig.yml", b"ruleDirs: [rules/ast-grep]\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(run_with(&repo, &[], None, None, &mut buf).is_err());
        dir.write("repo/rules/ast-grep/primitive-obsession.yml", b"id: r\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(run_with(&repo, &[], None, None, &mut buf).is_err());
        prop_assert!(run_with(&repo, &[], Some("/nonexistent/sg"), None, &mut buf).is_err());
        dir.write(&format!("repo/crates/{pkg}/src/lib.rs"), b"pub fn ok() {}\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(run_with(&repo, &[], Some("/nonexistent/sg"), None, &mut buf).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let fake_sg = dir.path.join("fake-sg");
            let write_sg = |body: &str| -> Result<(), String> {
                fs::write(&fake_sg, body).map_err(|e| format!("write fake sg: {e}"))?;
                fs::set_permissions(&fake_sg, fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("chmod fake sg: {e}"))
            };
            let fake_str = fake_sg.to_string_lossy().into_owned();

            // Exit 0 with 0 findings -> passes both Report and Strict.
            write_sg("#!/bin/sh\nexit 0\n").map_err(TestCaseError::fail)?;
            buf.clear();
            prop_assert!(run_with(&repo, &[], Some(&fake_str), None, &mut buf).is_ok());
            prop_assert!(
                run_with(&repo, &["--strict".to_owned()], Some(&fake_str), None, &mut buf).is_ok()
            );

            // Failing writer triggers write_all error.
            let mut fail_w = FailingWriter;
            prop_assert!(run_with(&repo, &[], Some(&fake_str), None, &mut fail_w).is_err());

            // Exit 1 with valid error finding -> allowed_error_exit: Report Ok, Strict Err.
            let diag = format!("crates/{pkg}/src/lib.rs:{line_no}:1: error[raw-str]: avoid raw");
            write_sg(&format!("#!/bin/sh\nprintf '%s\\n' '{diag}'\nexit 1\n"))
                .map_err(TestCaseError::fail)?;
            buf.clear();
            prop_assert!(run_with(&repo, &[], Some(&fake_str), None, &mut buf).is_ok());
            prop_assert!(
                run_with(&repo, &["--strict".to_owned()], Some(&fake_str), None, &mut buf).is_err()
            );

            // Exit 1 with 0 findings + stderr fails closed.
            write_sg("#!/bin/sh\necho bad config >&2\nexit 1\n").map_err(TestCaseError::fail)?;
            prop_assert!(run_with(&repo, &[], Some(&fake_str), None, &mut buf).is_err());

            // Exit 2 with empty stderr fails closed with fallback message.
            write_sg("#!/bin/sh\nexit 2\n").map_err(TestCaseError::fail)?;
            prop_assert!(run_with(&repo, &[], Some(&fake_str), None, &mut buf).is_err());

            // Invalid diagnostic output fails parse_short_report.
            write_sg("#!/bin/sh\nprintf 'garbage\\n'\nexit 0\n").map_err(TestCaseError::fail)?;
            prop_assert!(run_with(&repo, &[], Some(&fake_str), None, &mut buf).is_err());
        }
    }
}
