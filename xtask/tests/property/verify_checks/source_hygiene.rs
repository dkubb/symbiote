use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    check_no_load_snapshot_unwrap_or_default, check_no_oracle_fingerprint_sort,
    check_no_oracle_fingerprint_sort_in_source, check_no_personal_paths,
    check_no_unbounded_process_helpers, find_load_snapshot_unwrap_or_default,
    find_personal_path_in_line, find_unbounded_process_helper,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new(label: &str) -> Result<Self, TestCaseError> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-prop-hygiene-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(TestCaseError::fail(format!("create_dir failed: {err}"))),
            }
        }
        Err(TestCaseError::fail("exhausted temp dir attempts"))
    }

    fn write(&self, rel: &str, content: &str) -> Result<(), TestCaseError> {
        self.write_bytes(rel, content.as_bytes())
    }

    fn write_bytes(&self, rel: &str, bytes: &[u8]) -> Result<(), TestCaseError> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| TestCaseError::fail(format!("create_dir_all failed: {err}")))?;
        }
        fs::write(&target, bytes).map_err(|err| TestCaseError::fail(format!("write failed: {err}")))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn slug() -> impl Strategy<Value = String> {
    "[a-z]{3,7}"
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn personal_path_detector_matches_only_user_home_prefixes(
        user in slug(),
        leaf in slug(),
        use_mac in any::<bool>(),
    ) {
        let mac_prefix = concat!("/", "Users", "/");
        let linux_prefix = concat!("/", "home", "/");
        let prefix = if use_mac { mac_prefix } else { linux_prefix };
        let bad_line = format!("let p = \"{prefix}{user}/{leaf}\";");
        prop_assert_eq!(find_personal_path_in_line(&bad_line), Some(prefix));

        let safe_line = format!("let p = \"/usr/local/{user}/{leaf}\";");
        prop_assert_eq!(find_personal_path_in_line(&safe_line), None);
    }

    #[test]
    fn load_snapshot_detector_catches_fallback_variants_and_ignores_safe_calls(
        var in "v_[a-z]{3,7}",
        fallback_kind in 0u8..3,
        via_ok in any::<bool>(),
        wrap_parens in any::<bool>(),
    ) {
        let fallback = match fallback_kind {
            0 => "unwrap_or_default()",
            1 => "unwrap_or(empty)",
            _ => "unwrap_or_else(Default::default)",
        };
        let load = format!("{var}.load_snapshot()");
        let recv = if wrap_parens { format!("({load})") } else { load };
        let chain = if via_ok { format!("{recv}.ok().{fallback}") } else { format!("{recv}.{fallback}") };
        let bad_src = format!("fn f() {{\n    let _ = {chain};\n    let _ = {chain};\n}}\n");
        prop_assert_eq!(find_load_snapshot_unwrap_or_default(&bad_src), Ok(Some(2)));

        let safe_src = format!(
            "fn ok({var}: &S) -> Result<(), ()> {{\n\
                let _ = {var}.load_snapshot()?;\n\
                let _ = {var}.other().unwrap_or_default();\n\
                let _ = {var}.ok(1).unwrap_or_default();\n\
                let _ = {var}.load_snapshot(1).unwrap_or_default();\n\
                let _ = x.unwrap_or_default();\n\
                Ok(())\n\
            }}\n"
        );
        prop_assert_eq!(find_load_snapshot_unwrap_or_default(&safe_src), Ok(None));

        let parse_err = find_load_snapshot_unwrap_or_default(&format!("fn {var}(")).is_err();
        prop_assert!(parse_err);
    }

    #[test]
    fn oracle_fingerprint_sort_check_enforces_no_sort_in_from_view(
        method_idx in 0usize..7,
        use_parens in any::<bool>(),
    ) {
        let methods = [
            "sort",
            "sort_by",
            "sort_by_key",
            "sort_by_cached_key",
            "sort_unstable",
            "sort_unstable_by",
            "sort_unstable_by_key",
        ];
        let method = methods[method_idx];
        let self_ty = if use_parens { "(StateFingerprint)" } else { "StateFingerprint" };
        let bad_src = format!(
            "impl {self_ty} {{\n\
                pub fn from_view() {{\n\
                    xs.{method}();\n\
                    ys.{method}();\n\
                }}\n\
            }}\n\
            impl StateFingerprint {{ pub fn other() {{}} }}\n"
        );
        let bad_err = check_no_oracle_fingerprint_sort_in_source(&bad_src).err().unwrap_or_default();
        let mentions_method = bad_err.contains(&format!(".{method}()"));
        prop_assert!(mentions_method);

        let clean_src = format!(
            "trait M {{}}\n\
            impl M for StateFingerprint {{}}\n\
            impl &StateFingerprint {{}}\n\
            impl Other {{ fn from_view() {{ xs.{method}(); }} }}\n\
            impl {self_ty} {{\n\
                const X: u8 = 1;\n\
                pub fn from_view() {{ let _ = xs.len(); }}\n\
                pub fn helper() {{ xs.{method}(); }}\n\
            }}\n"
        );
        prop_assert_eq!(check_no_oracle_fingerprint_sort_in_source(&clean_src), Ok(()));

        let missing_err = check_no_oracle_fingerprint_sort_in_source("struct Other;").is_err();
        prop_assert!(missing_err);
        let syntax_err = check_no_oracle_fingerprint_sort_in_source("impl StateFingerprint {").is_err();
        prop_assert!(syntax_err);
    }

    #[test]
    fn unbounded_process_helper_detector_catches_forbidden_calls_and_allows_bounded(
        var in "v_[a-z]{3,7}",
        kind in 0u8..5,
    ) {
        let bad_stmt = match kind {
            0 => "std::process::Command::new(\"/bin/kill\").spawn()",
            1 => "Command::new(\"/bin/ps\").spawn()",
            2 => "cmd.output()",
            3 => "child.wait_with_output()",
            _ => "Command::new(\"/bin/sh\").arg(\"-c\").status()",
        };
        let bad_src = format!("fn {var}() {{ let _ = {bad_stmt}; other(); x.y(); }}\n");
        let found = find_unbounded_process_helper(&bad_src);
        let is_some = matches!(found, Ok(Some((_, 1))));
        prop_assert!(is_some);

        let safe_src = format!(
            "fn {var}(program: &str, task: &T, cb: fn(), fns: &[fn()]) {{\n\
                cb();\n\
                (cb)();\n\
                fns[0]();\n\
                let _ = single_call();\n\
                let _ = Other::new(\"/bin/kill\");\n\
                let _ = Command::other(\"/bin/kill\");\n\
                let _ = Command::new();\n\
                let _ = Command::new(123);\n\
                let _ = task.status();\n\
                let _ = task.status(1);\n\
                let _ = task.output(1);\n\
                let _ = task.wait_with_output(1);\n\
                let _ = Command::new(\"/bin/echo\").spawn();\n\
                let _ = Command::new(program).env_clear().spawn();\n\
            }}\n"
        );
        prop_assert_eq!(find_unbounded_process_helper(&safe_src), Ok(None));

        let syntax_err = find_unbounded_process_helper(&format!("fn {var}(")).is_err();
        prop_assert!(syntax_err);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn repo_hygiene_checks_enforce_invariants_and_fail_closed_on_io_and_syntax_errors(
        name in slug(),
        root_idx in 0usize..4,
    ) {
        let dir = PropTempDir::new("repo")?;
        dir.write(&format!("crates/{name}/src/lib.rs"), "pub fn ok() {}\n")?;
        dir.write(
            &format!("crates/{name}/src/README.md"),
            "Command::new(\"/bin/kill\").output()\n",
        )?;
        dir.write(
            &format!("crates/{name}/tests/t.rs"),
            "fn t() { let _ = Command::new(\"/bin/sh\").output(); }\n",
        )?;
        dir.write("apps/cli/src/main.rs", "fn main() {}\n")?;
        dir.write("spec/demo.feature", "Feature: Demo\n")?;
        dir.write("xtask/src/main.rs", "fn main() {}\n")?;
        dir.write(
            "crates/symbiote-sim/src/oracle.rs",
            "impl StateFingerprint { pub fn from_view() {} }\n",
        )?;

        prop_assert_eq!(check_no_personal_paths(&dir.path), Ok(()));
        prop_assert_eq!(check_no_load_snapshot_unwrap_or_default(&dir.path), Ok(()));
        prop_assert_eq!(check_no_oracle_fingerprint_sort(&dir.path), Ok(()));
        prop_assert_eq!(check_no_unbounded_process_helpers(&dir.path), Ok(()));

        let targets = [
            format!("crates/{name}/src/lib.rs"),
            "apps/cli/src/main.rs".to_owned(),
            "spec/demo.feature".to_owned(),
            "xtask/src/main.rs".to_owned(),
        ];
        let leak_dir = PropTempDir::new("leak")?;
        let mac = concat!("const P: &str = \"", "/", "Users", "/alice/p\";\n");
        leak_dir.write(&targets[root_idx], mac)?;
        let leak_err = check_no_personal_paths(&leak_dir.path).is_err();
        prop_assert!(leak_err);

        dir.write(
            "apps/cli/src/main.rs",
            "fn bad(s: &S) { let _ = s.load_snapshot().unwrap_or_default(); let _ = Command::new(\"/bin/ps\").spawn(); }\n",
        )?;
        let snap_err = check_no_load_snapshot_unwrap_or_default(&dir.path).is_err();
        let proc_err = check_no_unbounded_process_helpers(&dir.path).is_err();
        prop_assert!(snap_err && proc_err);

        dir.write(
            "crates/symbiote-sim/src/oracle.rs",
            "impl StateFingerprint { pub fn from_view() { xs.sort(); } }\n",
        )?;
        let oracle_err = check_no_oracle_fingerprint_sort(&dir.path).is_err();
        prop_assert!(oracle_err);

        let broken = PropTempDir::new("broken")?;
        broken.write(&format!("crates/{name}/src/lib.rs"), "fn broken(\n")?;
        let snap_parse = check_no_load_snapshot_unwrap_or_default(&broken.path).is_err();
        let proc_parse = check_no_unbounded_process_helpers(&broken.path).is_err();
        let oracle_missing = check_no_oracle_fingerprint_sort(&broken.path).is_err();
        prop_assert!(snap_parse && proc_parse && oracle_missing);

        broken.write_bytes(&format!("crates/{name}/src/lib.rs"), &[0xff])?;
        let p_utf8 = check_no_personal_paths(&broken.path).is_err();
        let s_utf8 = check_no_load_snapshot_unwrap_or_default(&broken.path).is_err();
        let u_utf8 = check_no_unbounded_process_helpers(&broken.path).is_err();
        prop_assert!(p_utf8 && s_utf8 && u_utf8);

        let file_root = PropTempDir::new("file-root")?;
        file_root.write("crates", "not a dir")?;
        let p_io = check_no_personal_paths(&file_root.path).is_err();
        let s_io = check_no_load_snapshot_unwrap_or_default(&file_root.path).is_err();
        let u_io = check_no_unbounded_process_helpers(&file_root.path).is_err();
        prop_assert!(p_io && s_io && u_io);
    }
}
