use std::fs;
use std::io;
use std::path::Path;

use proptest::prelude::*;
use serde_json::json;

use super::{
    aggregate_dst_coverage_by_crate, forbidden_dst_coverage_target_selector,
    format_dst_coverage_table, is_negative_numeric_value, plan_dst_coverage_run_args,
    run_dst_coverage, run_dst_coverage_with, short_option_empty_attached_flag,
    short_option_value_flag,
};
use crate::domain::{AxisCounts, CoverageTotals};

struct FailWriter;

impl io::Write for FailWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::other("write fail"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
fn write_script(path: &Path, body: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::write(path, body).map_err(|e| e.to_string())?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(6))]

    #[test]
    fn dst_cov_arg_planner_rejects_target_selectors_and_normalizes_libtest_and_nextest_flags(
        neg_val in 1u16..100,
        filter_name in "[a-z][a-z0-9_]{1,10}",
    ) {
        // Empty args & direct short/selector edge cases ("", "-", positional)
        let empty = plan_dst_coverage_run_args(&[]);
        prop_assert!(empty.is_ok());
        prop_assert_eq!(forbidden_dst_coverage_target_selector(""), None);
        prop_assert_eq!(forbidden_dst_coverage_target_selector("-"), None);
        prop_assert_eq!(forbidden_dst_coverage_target_selector(&filter_name), None);
        prop_assert_eq!(short_option_value_flag(""), None);
        prop_assert_eq!(short_option_value_flag("-"), None);
        prop_assert_eq!(short_option_empty_attached_flag(""), None);
        prop_assert_eq!(short_option_empty_attached_flag("-"), None);

        // Negative numeric value matcher
        let neg_str = format!("-{neg_val}");
        prop_assert!(is_negative_numeric_value(&neg_str));
        prop_assert!(!is_negative_numeric_value(&filter_name));
        prop_assert!(!is_negative_numeric_value("-"));

        // Every forbidden long target selector & short -p selector (clustered & standalone)
        let forbidden_longs = [
            "--lib", "--bins", "--bin", "--examples", "--example", "--benches", "--bench",
            "--tests", "--test", "--all-targets", "--workspace", "--all", "--package",
            "--manifest-path", "--exclude", "--exclude-from-test", "--exclude-from-report",
            "--doc", "--doctests", "--dep-coverage", "--cargo-metadata", "--archive-file",
            "--nextest-archive-file", "--archive-format", "--extract-to", "--extract-overwrite",
            "--persist-extract-tempdir", "--binaries-metadata", "--workspace-remap",
            "--target-dir-remap", "--build-dir-remap",
            "--package=symbiote-kernel",
            "-p", "-vp",
        ];
        for flag in forbidden_longs {
            prop_assert!(plan_dst_coverage_run_args(&[flag.to_owned()]).is_err());
        }
        // Short value option consuming 'p' as its attached value (e.g. -Ep or -jp) is NOT forbidden!
        prop_assert!(plan_dst_coverage_run_args(&["-E".to_owned(), "test(a)".to_owned()]).is_ok());
        prop_assert!(plan_dst_coverage_run_args(&["-Ep".to_owned()]).is_ok());
        prop_assert!(plan_dst_coverage_run_args(&["-j".to_owned(), neg_str.clone()]).is_ok());
        prop_assert!(plan_dst_coverage_run_args(&["--jobs".to_owned(), neg_str.clone()]).is_ok());
        prop_assert!(plan_dst_coverage_run_args(&["--test-threads".to_owned(), neg_str.clone()]).is_ok());
        prop_assert!(plan_dst_coverage_run_args(&["--build-jobs".to_owned(), neg_str.clone()]).is_ok());
        prop_assert!(plan_dst_coverage_run_args(&["-v".to_owned()]).is_ok());
        prop_assert!(plan_dst_coverage_run_args(&["--timings=1".to_owned()]).is_ok());
        prop_assert!(plan_dst_coverage_run_args(&["--status-level=all".to_owned()]).is_ok());
        prop_assert!(plan_dst_coverage_run_args(&["--status-level".to_owned(), "all".to_owned()]).is_ok());
        prop_assert!(plan_dst_coverage_run_args(&["--no-capture".to_owned()]).is_ok());

        // Emulated libtest flags pre-sep and post-sep (--exact, --ignored, --include-ignored, --skip, --skip=, literal `-`, nested `--`)
        let pre_exact = plan_dst_coverage_run_args(&[
            "--exact".to_owned(),
            "-".to_owned(),
            filter_name.clone(),
            "--ignored".to_owned(),
            "--include-ignored".to_owned(),
            "--skip=foo".to_owned(),
            "--skip".to_owned(),
            "bar".to_owned(),
            "--".to_owned(),
            "-".to_owned(),
            "--skip=baz".to_owned(),
            "extra".to_owned(),
            "--".to_owned(),
            "after_double".to_owned(),
        ]);
        prop_assert!(pre_exact.is_ok());

        // Pre-sep without --exact with post-sep and trailing literal `-`
        let no_exact = plan_dst_coverage_run_args(&[
            filter_name.clone(),
            "--".to_owned(),
            "-".to_owned(),
            "post_pat".to_owned(),
        ]);
        prop_assert!(no_exact.is_ok());
        // Pre-sep without --exact and without post-sep (only positional)
        prop_assert!(plan_dst_coverage_run_args(std::slice::from_ref(&filter_name)).is_ok());

        // Error branches: empty attached value, missing value, dash value, forbidden value, bad --skip, valued --exact/--ignored/--include-ignored
        let bad_cases: &[&[&str]] = &[
            &["--status-level="],
            &["--timings="],
            &["-E="],
            &["-j="],
            &["--status-level"],
            &["-E"],
            &["--status-level", ""],
            &["--status-level", "-bad"],
            &["--status-level", "--package"],
            &["--jobs", "-abc"],
            &["--skip="],
            &["--skip=-bad"],
            &["--skip"],
            &["--skip", ""],
            &["--skip", "-bad"],
            &["--ignored=true"],
            &["--include-ignored=true"],
            &["--exact=true"],
            &["--", "--skip"],
            &["--", "--exact=1"],
        ];
        for case in bad_cases {
            let owned: Vec<String> = case.iter().map(|s| (*s).to_owned()).collect();
            prop_assert!(plan_dst_coverage_run_args(&owned).is_err());
        }
    }

    #[test]
    fn aggregate_format_and_run_dst_coverage_enforce_accounting_and_process_errors(
        cov in 0u64..100,
        miss in 0u64..50,
        tag in "[a-z0-9]{3,8}",
    ) {
        // Parse errors: bad JSON, empty data, bad axis (regions, functions, lines), overflow
        prop_assert!(aggregate_dst_coverage_by_crate("not-json").is_err());
        let empty_data = r#"{"data":[]}"#;
        prop_assert!(aggregate_dst_coverage_by_crate(empty_data).is_err());
        let bad_reg = json!({"data":[{"files":[{"filename":"crates/symbiote-kernel/src/a.rs","summary":{"regions":{"count":1,"covered":2},"functions":{"count":1,"covered":1},"lines":{"count":1,"covered":1}}}]}]}).to_string();
        let bad_fn = json!({"data":[{"files":[{"filename":"crates/symbiote-kernel/src/a.rs","summary":{"regions":{"count":1,"covered":1},"functions":{"count":1,"covered":2},"lines":{"count":1,"covered":1}}}]}]}).to_string();
        let bad_ln = json!({"data":[{"files":[{"filename":"crates/symbiote-kernel/src/a.rs","summary":{"regions":{"count":1,"covered":1},"functions":{"count":1,"covered":1},"lines":{"count":1,"covered":2}}}]}]}).to_string();
        prop_assert!(aggregate_dst_coverage_by_crate(&bad_reg).is_err());
        prop_assert!(aggregate_dst_coverage_by_crate(&bad_fn).is_err());
        prop_assert!(aggregate_dst_coverage_by_crate(&bad_ln).is_err());

        // Overflow inside aggregate_dst_coverage_by_crate & format_dst_coverage_table
        let ovf_json = json!({"data":[{"files":[
            {"filename":"crates/symbiote-kernel/src/a.rs","summary":{"regions":{"count":u64::MAX,"covered":u64::MAX},"functions":{"count":1,"covered":1},"lines":{"count":1,"covered":1}}},
            {"filename":"crates/symbiote-kernel/src/b.rs","summary":{"regions":{"count":1,"covered":1},"functions":{"count":1,"covered":1},"lines":{"count":1,"covered":1}}}
        ]}]}).to_string();
        prop_assert!(aggregate_dst_coverage_by_crate(&ovf_json).is_err());

        if let (Ok(max_a), Ok(one_a)) = (
            AxisCounts::try_new(u64::MAX, u64::MAX, 0),
            AxisCounts::try_new(1, 1, 0),
        ) {
            let t_max = CoverageTotals::new(max_a, one_a, one_a, AxisCounts::zero());
            let t_one = CoverageTotals::new(one_a, one_a, one_a, AxisCounts::zero());
            prop_assert!(
                format_dst_coverage_table(&[("a".to_owned(), t_max), ("b".to_owned(), t_one)])
                    .is_err()
            );
        }

        // Valid multi-crate JSON skipping symbiote-sim & non-symbiote paths + windows separator
        let total = cov + miss;
        let ok_json = json!({"data":[{"files":[
            {"filename":"crates\\symbiote-kernel\\src\\lib.rs","summary":{"regions":{"count":total,"covered":cov},"functions":{"count":total,"covered":cov},"lines":{"count":total,"covered":cov}}},
            {"filename":"crates/symbiote-sim/src/lib.rs","summary":{"regions":{"count":10,"covered":10},"functions":{"count":10,"covered":10},"lines":{"count":10,"covered":10}}},
            {"filename":"apps/symbiote/src/main.rs","summary":{"regions":{"count":10,"covered":10},"functions":{"count":10,"covered":10},"lines":{"count":10,"covered":10}}}
        ]}]}).to_string();
        let rows = aggregate_dst_coverage_by_crate(&ok_json);
        prop_assert!(rows.is_ok());
        if let Ok(r) = rows {
            prop_assert_eq!(r.len(), 1);
            prop_assert_eq!(r[0].0.as_str(), "symbiote-kernel");
            let tbl = format_dst_coverage_table(&r);
            prop_assert!(tbl.is_ok());
            if let Ok(s) = tbl {
                prop_assert!(s.contains("symbiote-kernel"));
                prop_assert!(s.contains("TOTAL"));
            }
        }

        // run_dst_coverage top-level error on forbidden selector
        let tmp = std::env::temp_dir().join(format!(
            "xtask-dstcov-prop-{}-{tag}",
            std::process::id()
        ));
        drop(fs::remove_dir_all(&tmp));
        prop_assert!(fs::create_dir_all(&tmp).is_ok());
        prop_assert!(run_dst_coverage(&tmp, &["--workspace".to_owned()]).is_err());

        // run_dst_coverage_with: bad cargo spawn, run_status err, report fail, non-utf8 stdout, write err, and full Ok
        let mut buf = Vec::new();
        prop_assert!(run_dst_coverage_with(&tmp, &["--workspace".to_owned()], "cargo", &mut buf).is_err());
        prop_assert!(run_dst_coverage_with(&tmp, &[], "/nonexistent/symbiote-missing-cargo", &mut buf).is_err());

        #[cfg(unix)]
        {
            // 1) nextest ok, report exits 1
            let s_fail_rep = tmp.join("fail_rep.sh");
            prop_assert!(write_script(&s_fail_rep, "#!/bin/sh\nif [ \"$2\" = \"report\" ]; then echo err >&2; exit 1; fi\nexit 0\n").is_ok());
            prop_assert!(run_dst_coverage_with(&tmp, &[], &s_fail_rep.to_string_lossy(), &mut buf).is_err());

            // 2) nextest ok, report emits invalid UTF-8
            let s_bad_utf8 = tmp.join("bad_utf8.sh");
            prop_assert!(write_script(&s_bad_utf8, "#!/bin/sh\nif [ \"$2\" = \"report\" ]; then printf '\\377\\376'; fi\nexit 0\n").is_ok());
            prop_assert!(run_dst_coverage_with(&tmp, &[], &s_bad_utf8.to_string_lossy(), &mut buf).is_err());

            // 3) nextest ok, report emits invalid JSON
            let s_bad_json = tmp.join("bad_json.sh");
            let bad_json_body = "#!/bin/sh\nif [ \"$2\" = \"report\" ]; then printf '{bad'; fi\nexit 0\n";
            prop_assert!(write_script(&s_bad_json, bad_json_body).is_ok());
            prop_assert!(run_dst_coverage_with(&tmp, &[], &s_bad_json.to_string_lossy(), &mut buf).is_err());

            // 4) nextest ok, report emits valid JSON -> Ok and FailWriter Err
            let s_ok = tmp.join("ok_cov.sh");
            let json_file = tmp.join("cov.json");
            prop_assert!(fs::write(&json_file, &ok_json).is_ok());
            let ok_body = format!(
                "#!/bin/sh\nif [ \"$2\" = \"report\" ]; then cat \"{}\"; fi\nexit 0\n",
                json_file.display()
            );
            prop_assert!(write_script(&s_ok, &ok_body).is_ok());
            prop_assert!(run_dst_coverage_with(&tmp, &[], &s_ok.to_string_lossy(), &mut buf).is_ok());
            prop_assert!(run_dst_coverage_with(&tmp, &[], &s_ok.to_string_lossy(), &mut FailWriter).is_err());

            // 5) nextest ok, report emits 2 crates whose combined totals overflow u64 in format_dst_coverage_table
            let tbl_ovf_json = json!({"data":[{"files":[
                {"filename":"crates/symbiote-kernel/src/a.rs","summary":{"regions":{"count":u64::MAX,"covered":u64::MAX},"functions":{"count":1,"covered":1},"lines":{"count":1,"covered":1}}},
                {"filename":"crates/symbiote-petri/src/b.rs","summary":{"regions":{"count":1,"covered":1},"functions":{"count":1,"covered":1},"lines":{"count":1,"covered":1}}}
            ]}]}).to_string();
            let ovf_file = tmp.join("ovf.json");
            prop_assert!(fs::write(&ovf_file, &tbl_ovf_json).is_ok());
            let s_ovf = tmp.join("ovf_cov.sh");
            let ovf_body = format!(
                "#!/bin/sh\nif [ \"$2\" = \"report\" ]; then cat \"{}\"; fi\nexit 0\n",
                ovf_file.display()
            );
            prop_assert!(write_script(&s_ovf, &ovf_body).is_ok());
            prop_assert!(run_dst_coverage_with(&tmp, &[], &s_ovf.to_string_lossy(), &mut buf).is_err());

            // 6) nextest succeeds and deletes script -> report spawn fails!
            let s_vanish = tmp.join("vanish.sh");
            prop_assert!(write_script(&s_vanish, "#!/bin/sh\nrm -f \"$0\"\nexit 0\n").is_ok());
            prop_assert!(run_dst_coverage_with(&tmp, &[], &s_vanish.to_string_lossy(), &mut buf).is_err());
        }

        drop(fs::remove_dir_all(&tmp));
    }
}
