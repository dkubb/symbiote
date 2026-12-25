use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{check_no_direct_os_clock_or_sleep, find_direct_os_clock_or_sleep};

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
            let path = base.join(format!("symbiote-prop-osclock-{label}-{pid}-{id}"));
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

fn alias_ident() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9]{2,6}".prop_map(|s| format!("alias_{s}"))
}

fn crate_slug() -> impl Strategy<Value = String> {
    "[a-z]{3,6}".prop_map(|s| format!("symbiote-prop-{s}"))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn direct_and_aliased_os_clock_calls_are_detected_and_cfg_test_is_exempt(
        alias in alias_ident(),
    ) {
        let cases = [
            (String::new(), "std::time::Instant::now()".to_owned(), "Instant::now"),
            ("use std::time::Instant;".to_owned(), "Instant::now()".to_owned(), "Instant::now"),
            (
                format!("use std::time::Instant as {alias};"),
                format!("{alias}::now()"),
                "Instant::now",
            ),
            (String::new(), "std::time::SystemTime::now()".to_owned(), "SystemTime::now"),
            (
                format!("use std::time::SystemTime as {alias};"),
                format!("{alias}::now()"),
                "SystemTime::now",
            ),
            (String::new(), "std::thread::sleep(d)".to_owned(), "thread::sleep"),
            (
                format!("use std::thread as {alias};"),
                format!("{alias}::sleep(d)"),
                "thread::sleep",
            ),
            ("use std::thread::sleep;".to_owned(), "sleep(d)".to_owned(), "thread::sleep"),
            (
                format!("use std::thread::sleep as {alias};"),
                format!("{alias}(d)"),
                "thread::sleep",
            ),
            ("use std::thread::*;".to_owned(), "sleep(d)".to_owned(), "thread::sleep"),
            (
                "use core::fmt::Debug;".to_owned(),
                "std::thread::sleep(d)".to_owned(),
                "thread::sleep",
            ),
            (String::new(), "adopt(std::thread::sleep)".to_owned(), "thread::sleep"),
        ];

        for (import_line, call_expr, expected_sym) in cases {
            let prod_src = format!("{import_line}\nfn run() {{\n    let _ = {call_expr};\n}}\n");
            let found = find_direct_os_clock_or_sleep(&prod_src);
            prop_assert_eq!(found, Ok(Some((expected_sym, 3))));

            let block_src =
                format!("fn run() {{\n    {import_line}\n    let _ = {call_expr};\n}}\n");
            let block_found = find_direct_os_clock_or_sleep(&block_src);
            prop_assert_eq!(block_found, Ok(Some((expected_sym, 3))));

            let mod_src = format!(
                "mod inner {{\n    {import_line}\n    pub fn run() {{ let _ = {call_expr}; }}\n}}\n"
            );
            let mod_found = find_direct_os_clock_or_sleep(&mod_src);
            prop_assert_eq!(mod_found, Ok(Some((expected_sym, 3))));

            let cfg_test_src = format!(
                "#[cfg(test)]\n{import_line}\n#[cfg(test)]\nmod tests {{\n    fn t() {{ let _ = {call_expr}; }}\n}}\n"
            );
            prop_assert_eq!(find_direct_os_clock_or_sleep(&cfg_test_src), Ok(None));
        }
    }

    #[test]
    fn visitor_short_circuits_and_exempts_cfg_test_impl_and_stmt_forms(
        custom_ty in alias_ident(),
    ) {
        let clean = format!(
            "mod ext;\nstruct {custom_ty};\nimpl {custom_ty} {{\n\
                const OK: usize = 1;\n\
                #[cfg(test)]\nconst T_CONST: usize = 2;\n\
                #[cfg(test)]\ntype TAlias = usize;\n\
                #[cfg(test)]\nfn t_fn() {{ let _ = std::time::Instant::now(); }}\n\
                #[cfg(test)]\nstd::stringify!(std::time::Instant::now());\n\
                fn verbatim_only();\n\
                fn now() {{}}\n\
                fn sleep() {{}}\n\
                fn other() {{}}\n\
                fn clean_body(&self) {{\n\
                    #[cfg(test)]\nlet _a = std::time::Instant::now();\n\
                    #[cfg(test)]\nfn nested() {{ std::thread::sleep(d); }}\n\
                    #[cfg(test)]\nprintln!(\"ok\");\n\
                    {custom_ty}::now();\n\
                    {custom_ty}::sleep();\n\
                    {custom_ty}::other();\n\
                    let _ = other_fn();\n\
                    let _ = #[cfg(test)] std::time::Instant::now;\n\
                    mod nested_clean {{ pub fn ok() {{}} }}\n\
                }}\n\
            }}\n"
        );
        prop_assert_eq!(find_direct_os_clock_or_sleep(&clean), Ok(None));

        let multi = format!(
            "fn a() {{\n\
                let _ = (std::time::Instant::now(), std::time::SystemTime::now());\n\
                {{ let _ = std::time::Instant::now(); }}\n\
            }}\n\
            fn b() {{ let _ = std::time::Instant::now(); }}\n\
            impl {custom_ty} {{\n\
                fn m1() {{ let _ = std::time::Instant::now(); }}\n\
                fn m2() {{ let _ = std::time::Instant::now(); }}\n\
            }}\n"
        );
        prop_assert_eq!(find_direct_os_clock_or_sleep(&multi), Ok(Some(("Instant::now", 2))));

        let multi_impl = format!(
            "impl {custom_ty} {{\n\
                fn m1() {{ let _ = std::time::Instant::now(); }}\n\
                fn m2() {{ let _ = std::time::SystemTime::now(); }}\n\
            }}\n"
        );
        prop_assert_eq!(find_direct_os_clock_or_sleep(&multi_impl), Ok(Some(("Instant::now", 2))));

        let parse_err = find_direct_os_clock_or_sleep(&format!("fn {custom_ty}(")).is_err();
        prop_assert!(parse_err);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn repo_scan_exempts_runtime_clock_rs_and_fails_closed_on_violations_and_errors(
        pkg in crate_slug(),
    ) {
        let dir = PropTempDir::new("scan")?;
        dir.write(
            "crates/symbiote-runtime/Cargo.toml",
            "[package]\nname = \"symbiote-runtime\"\n",
        )?;
        dir.write(
            "crates/symbiote-runtime/src/clock.rs",
            "pub fn now() { let _ = std::time::Instant::now(); std::thread::sleep(d); }\n",
        )?;
        dir.write("crates/symbiote-runtime/src/README.txt", "Instant::now()\n")?;
        dir.write("crates/no-src/Cargo.toml", "[package]\nname = \"no-src\"\n")?;
        dir.write(
            &format!("crates/{pkg}/Cargo.toml"),
            &format!("[package]\nname = \"{pkg}\"\n"),
        )?;
        dir.write(&format!("crates/{pkg}/src/lib.rs"), "pub fn ok() {}\n")?;
        dir.write(
            &format!("crates/{pkg}/tests/t.rs"),
            "fn t() { let _ = std::time::Instant::now(); }\n",
        )?;
        prop_assert_eq!(check_no_direct_os_clock_or_sleep(&dir.path), Ok(()));

        dir.write(
            &format!("crates/{pkg}/src/lib.rs"),
            "pub fn bad() { let _ = std::time::Instant::now(); }\n",
        )?;
        let err = check_no_direct_os_clock_or_sleep(&dir.path).err().unwrap_or_default();
        let has_expected =
            err.contains("Instant::now") && err.contains(&format!("crates/{pkg}/src/lib.rs:1"));
        prop_assert!(has_expected);

        dir.write(&format!("crates/{pkg}/src/lib.rs"), "fn broken(\n")?;
        let syntax_err = check_no_direct_os_clock_or_sleep(&dir.path).is_err();
        prop_assert!(syntax_err);

        dir.write_bytes(&format!("crates/{pkg}/src/lib.rs"), &[0xff])?;
        let utf8_err = check_no_direct_os_clock_or_sleep(&dir.path).is_err();
        prop_assert!(utf8_err);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let locked_crates = PropTempDir::new("locked-crates")?;
            let cdir = locked_crates.path.join("crates");
            fs::create_dir_all(&cdir).map_err(|e| TestCaseError::fail(e.to_string()))?;
            fs::set_permissions(&cdir, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let err_crates = check_no_direct_os_clock_or_sleep(&locked_crates.path).is_err();
            drop(fs::set_permissions(&cdir, fs::Permissions::from_mode(0o755)));
            prop_assert!(err_crates);

            let locked = PropTempDir::new("locked-src")?;
            locked.write(
                &format!("crates/{pkg}/Cargo.toml"),
                &format!("[package]\nname = \"{pkg}\"\n"),
            )?;
            let sub = locked.path.join(format!("crates/{pkg}/src/locked"));
            fs::create_dir_all(&sub).map_err(|e| TestCaseError::fail(e.to_string()))?;
            fs::set_permissions(&sub, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let locked_err = check_no_direct_os_clock_or_sleep(&locked.path).is_err();
            drop(fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)));
            prop_assert!(locked_err);
        }
    }
}
