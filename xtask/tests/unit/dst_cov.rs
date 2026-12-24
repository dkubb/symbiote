use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    aggregate_dst_coverage_by_crate, forbidden_dst_coverage_target_selector,
    format_dst_coverage_table, run_dst_coverage, run_dst_coverage_with,
    short_option_empty_attached_flag, short_option_value_flag,
};
use crate::domain::{AxisCounts, CoverageTotals};

static DST_COV_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct DstCovTempDir {
    path: PathBuf,
}

impl DstCovTempDir {
    fn new(label: &str) -> Result<Self, String> {
        let id = DST_COV_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-xtask-dst-cov-{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).map_err(|e| e.to_string())?;
        Ok(Self { path })
    }

    #[cfg(unix)]
    fn write_executable_script(&self, name: &str, body: &str) -> Result<PathBuf, String> {
        use std::io::Write as _;
        use std::process::{Command, Stdio};

        let target = self.path.join(name);
        let mut child = Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 0755 \"$1\"", "_"])
            .arg(&target)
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
        Ok(target)
    }
}

impl Drop for DstCovTempDir {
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

#[test]
fn short_option_and_selector_helpers_handle_non_option_bare_dash_and_non_value_flags() {
    assert_eq!(forbidden_dst_coverage_target_selector("-"), None);
    assert_eq!(forbidden_dst_coverage_target_selector("plain"), None);

    assert_eq!(short_option_value_flag("plain"), None);
    assert_eq!(short_option_value_flag("-"), None);
    assert_eq!(short_option_value_flag("--long"), None);
    assert_eq!(short_option_value_flag("-q"), None);
    assert_eq!(short_option_value_flag("-j"), Some('j'));

    assert_eq!(short_option_empty_attached_flag("plain"), None);
    assert_eq!(short_option_empty_attached_flag("-"), None);
    assert_eq!(short_option_empty_attached_flag("--long"), None);
    assert_eq!(short_option_empty_attached_flag("-q"), None);
    assert_eq!(short_option_empty_attached_flag("-j="), Some("-j"));
}

#[test]
fn aggregate_and_format_reject_invalid_axes_and_u64_overflow() -> Result<(), String> {
    let bad_functions = r#"{"data":[{"files":[{"filename":"crates/symbiote-kernel/src/lib.rs","summary":{"regions":{"count":1,"covered":1},"functions":{"count":1,"covered":2},"lines":{"count":1,"covered":1}}}]}]}"#;
    assert!(aggregate_dst_coverage_by_crate(bad_functions).is_err());

    let bad_lines = r#"{"data":[{"files":[{"filename":"crates/symbiote-kernel/src/lib.rs","summary":{"regions":{"count":1,"covered":1},"functions":{"count":1,"covered":1},"lines":{"count":1,"covered":2}}}]}]}"#;
    assert!(aggregate_dst_coverage_by_crate(bad_lines).is_err());

    let overflow_same_crate = format!(
        r#"{{"data":[{{"files":[
            {{"filename":"crates/symbiote-kernel/src/a.rs","summary":{{"regions":{{"count":{max},"covered":{max}}},"functions":{{"count":1,"covered":1}},"lines":{{"count":1,"covered":1}}}}}},
            {{"filename":"crates/symbiote-kernel/src/b.rs","summary":{{"regions":{{"count":1,"covered":1}},"functions":{{"count":1,"covered":1}},"lines":{{"count":1,"covered":1}}}}}}
        ]}}]}}"#,
        max = u64::MAX
    );
    let err = aggregate_dst_coverage_by_crate(&overflow_same_crate);
    assert!(err.as_ref().is_err_and(|m| m.contains("overflowed u64")));

    let max_axis = AxisCounts::try_new(u64::MAX, u64::MAX, 0).map_err(|e| e.to_string())?;
    let one_axis = AxisCounts::try_new(1, 1, 0).map_err(|e| e.to_string())?;
    let max_totals = CoverageTotals::new(max_axis, one_axis, one_axis, AxisCounts::zero());
    let one_totals = CoverageTotals::new(one_axis, one_axis, one_axis, AxisCounts::zero());
    let table_overflow = format_dst_coverage_table(&[
        ("symbiote-a".to_owned(), max_totals),
        ("symbiote-b".to_owned(), one_totals),
    ]);
    assert!(table_overflow.as_ref().is_err_and(|m| m.contains("overflowed u64")));

    // Public `run_dst_coverage` validates target selector before spawning cargo.
    let bad_run = run_dst_coverage(Path::new("."), &["--package".to_owned()]);
    assert!(bad_run.as_ref().is_err_and(|m| m.contains("target selector `--package`")));
    Ok(())
}

#[cfg(unix)]
#[test]
fn run_dst_coverage_with_executes_stages_renders_table_and_propagates_errors() -> Result<(), String>
{
    let dir = DstCovTempDir::new("exec")?;
    let valid_json = r#"{"data":[{"files":[{"filename":"crates/symbiote-petri/src/lib.rs","summary":{"regions":{"count":10,"covered":9},"functions":{"count":2,"covered":2},"lines":{"count":8,"covered":8}}}]}]}"#;

    let ok_cargo = dir.write_executable_script(
        "fake-cargo-ok",
        &format!(
            "#!/bin/sh\nif [ \"$2\" = \"report\" ]; then\n  printf '%s' '{valid_json}'\nfi\nexit 0\n"
        ),
    )?;
    let mut out = Vec::new();
    run_dst_coverage_with(&dir.path, &[], ok_cargo.to_str().ok_or("utf8 path")?, &mut out)?;
    let rendered = String::from_utf8(out).map_err(|e| e.to_string())?;
    assert!(rendered.contains("DST-ONLY PRODUCTION COVERAGE"));
    assert!(rendered.contains("symbiote-petri"));
    assert!(rendered.contains("TOTAL"));
    assert!(rendered.contains("(lines: 8/8)"));

    // Writer failure propagates cleanly.
    let write_err = run_dst_coverage_with(
        &dir.path,
        &[],
        ok_cargo.to_str().ok_or("utf8 path")?,
        &mut FailingWriter,
    );
    assert!(write_err.as_ref().is_err_and(|m| m.contains("failed to write DST coverage report")));

    // Nextest stage failure.
    let fail_nextest = dir.write_executable_script(
        "fake-cargo-fail-nextest",
        "#!/bin/sh\nif [ \"$2\" = \"nextest\" ]; then exit 4; fi\nexit 0\n",
    )?;
    let mut scratch = Vec::new();
    let nextest_err = run_dst_coverage_with(
        &dir.path,
        &[],
        fail_nextest.to_str().ok_or("utf8 path")?,
        &mut scratch,
    );
    assert!(nextest_err.as_ref().is_err_and(|m| m.contains("exited with")));

    // Report stage non-zero exit.
    let fail_report = dir.write_executable_script(
        "fake-cargo-fail-report",
        "#!/bin/sh\nif [ \"$2\" = \"report\" ]; then printf 'err\\n' >&2; exit 5; fi\nexit 0\n",
    )?;
    let report_err = run_dst_coverage_with(
        &dir.path,
        &[],
        fail_report.to_str().ok_or("utf8 path")?,
        &mut scratch,
    );
    assert!(report_err.as_ref().is_err_and(|m| m.contains("`cargo llvm-cov report` exited with")));

    // Report stage non-UTF-8 stdout.
    let bad_utf8 = dir.write_executable_script(
        "fake-cargo-bad-utf8",
        "#!/bin/sh\nif [ \"$2\" = \"report\" ]; then printf '\\377\\376'; fi\nexit 0\n",
    )?;
    let utf8_err =
        run_dst_coverage_with(&dir.path, &[], bad_utf8.to_str().ok_or("utf8 path")?, &mut scratch);
    assert!(utf8_err.as_ref().is_err_and(|m| m.contains("non-UTF-8 JSON")));

    // Report stage invalid JSON.
    let bad_json = dir.write_executable_script(
        "fake-cargo-bad-json",
        "#!/bin/sh\nif [ \"$2\" = \"report\" ]; then printf '{{bad'; fi\nexit 0\n",
    )?;
    let json_err =
        run_dst_coverage_with(&dir.path, &[], bad_json.to_str().ok_or("utf8 path")?, &mut scratch);
    assert!(json_err.as_ref().is_err_and(|m| m.contains("failed to parse DST llvm-cov JSON")));

    // Report stage table overflow across two crates propagates through `run_dst_coverage_with`.
    let overflow_json = format!(
        r#"{{"data":[{{"files":[
            {{"filename":"crates/symbiote-a/src/lib.rs","summary":{{"regions":{{"count":{max},"covered":{max}}},"functions":{{"count":1,"covered":1}},"lines":{{"count":1,"covered":1}}}}}},
            {{"filename":"crates/symbiote-b/src/lib.rs","summary":{{"regions":{{"count":1,"covered":1}},"functions":{{"count":1,"covered":1}},"lines":{{"count":1,"covered":1}}}}}}
        ]}}]}}"#,
        max = u64::MAX
    );
    let overflow_cargo = dir.write_executable_script(
        "fake-cargo-overflow",
        &format!(
            "#!/bin/sh\nif [ \"$2\" = \"report\" ]; then\n  printf '%s' '{overflow_json}'\nfi\nexit 0\n"
        ),
    )?;
    let overflow_err = run_dst_coverage_with(
        &dir.path,
        &[],
        overflow_cargo.to_str().ok_or("utf8 path")?,
        &mut scratch,
    );
    assert!(overflow_err.as_ref().is_err_and(|m| m.contains("overflowed u64")));

    // Report stage spawn failure: fake cargo removes itself during `nextest` so the subsequent
    // `Command::new(cargo_program)` for `report` fails to spawn.
    let self_deleting = dir.write_executable_script(
        "fake-cargo-vanish",
        "#!/bin/sh\nif [ \"$2\" = \"nextest\" ]; then rm -f \"$0\"; fi\nexit 0\n",
    )?;
    let spawn_err = run_dst_coverage_with(
        &dir.path,
        &[],
        self_deleting.to_str().ok_or("utf8 path")?,
        &mut scratch,
    );
    assert!(
        spawn_err.as_ref().is_err_and(|m| m.contains("failed to spawn `cargo llvm-cov report`"))
    );

    Ok(())
}
