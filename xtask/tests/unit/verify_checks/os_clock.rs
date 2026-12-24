use super::*;

#[test]
fn direct_os_clock_detector_catches_direct_and_aliased_calls_and_skips_cfg_test()
-> Result<(), String> {
    let clean = "\
use symbiote_runtime::ClockPort;

pub fn tick<C: ClockPort>(clock: &C) {
    // std::time::Instant::now()
    let _comment = \"std::thread::sleep(dur)\";
    let _now = clock.now();
    clock.sleep(core::time::Duration::from_millis(1));
}

#[cfg(test)]
mod tests {
    #[test]
    fn allowed_in_test_mod() {
        let _ = std::time::Instant::now();
        let _ = std::time::SystemTime::now();
        std::thread::sleep(core::time::Duration::from_millis(1));
    }
}

struct Holder;

impl Holder {
    const OK_CONST: usize = 1;
    #[cfg(test)]
    const TEST_CONST: usize = 2;
    #[cfg(test)]
    type TestAlias = usize;
    #[cfg(test)]
    fn test_only_helper() {
        let _ = std::time::Instant::now();
    }
    #[cfg(test)]
    std::stringify!(std::time::Instant::now());

    fn clean_method(&self) {
        #[cfg(test)]
        let _t = std::time::Instant::now();
        #[cfg(test)]
        fn inner_test() {
            std::thread::sleep(core::time::Duration::from_millis(1));
        }
        #[cfg(test)]
        println!(\"test\");
        let _x = 1usize;
        mod inner {
            use symbiote_runtime::ClockPort;
            pub fn run<C: ClockPort>(c: &C) {
                let _ = c.now();
            }
        }
        let _ = _x;
    }
}
";
    assert_eq!(find_direct_os_clock_or_sleep(clean)?, None);

    let cases: &[(&str, &str)] = &[
        ("fn f() { let _ = std::time::Instant::now(); }", "Instant::now"),
        ("use std::time::Instant;\nfn f() { let _ = Instant::now(); }", "Instant::now"),
        (
            "use std::time::Instant as OsInstant;\nfn f() { let _ = OsInstant::now(); }",
            "Instant::now",
        ),
        ("fn f() { let _ = std::time::SystemTime::now(); }", "SystemTime::now"),
        ("use std::time::SystemTime as Wall;\nfn f() { let _ = Wall::now(); }", "SystemTime::now"),
        ("fn f() { std::thread::sleep(d); }", "thread::sleep"),
        ("use std::thread as th;\nfn f() { th::sleep(d); }", "thread::sleep"),
        ("use std::thread::sleep;\nfn f() { sleep(d); }", "thread::sleep"),
        ("use std::thread::sleep as nap;\nfn f() { nap(d); }", "thread::sleep"),
        ("use std::thread::*;\nfn f() { sleep(d); }", "thread::sleep"),
        ("fn f() { adopt(std::thread::sleep); }", "thread::sleep"),
        (
            "fn f() { use std::time::Instant as LocalInst; let _ = LocalInst::now(); }",
            "Instant::now",
        ),
        (
            "mod sub { use std::time::SystemTime; pub fn now() { let _ = SystemTime::now(); } }",
            "SystemTime::now",
        ),
    ];

    for &(src, expected_symbol) in cases {
        let found = find_direct_os_clock_or_sleep(src)?;
        assert!(
            found.is_some_and(|(sym, _)| sym == expected_symbol),
            "expected `{expected_symbol}` for source `{src}`, got `{found:?}`"
        );
    }

    assert!(find_direct_os_clock_or_sleep("fn broken(").is_err());
    Ok(())
}

#[test]
fn direct_os_clock_check_allows_clock_rs_and_rejects_other_crate_sources() -> Result<(), String> {
    let dir = TempDir::new("os-clock-ratchet")?;
    dir.write(
        "crates/symbiote-runtime/Cargo.toml",
        "[package]\nname = \"symbiote-runtime\"\nversion = \"0.0.0\"\n",
    )?;
    dir.write(
        "crates/symbiote-runtime/src/clock.rs",
        "pub fn now() { let _ = std::time::Instant::now(); std::thread::sleep(d); }\n",
    )?;
    dir.write("crates/symbiote-runtime/src/README.txt", "Instant::now()\n")?;
    dir.write(
        "crates/empty-crate/Cargo.toml",
        "[package]\nname = \"empty-crate\"\nversion = \"0.0.0\"\n",
    )?;
    dir.write(
        "crates/symbiote-adapter-cli/Cargo.toml",
        "[package]\nname = \"symbiote-adapter-cli\"\nversion = \"0.0.0\"\n",
    )?;
    dir.write("crates/symbiote-adapter-cli/src/lib.rs", "pub fn ok() {}\n")?;
    dir.write(
        "crates/symbiote-adapter-cli/tests/unit.rs",
        "fn t() { let _ = std::time::Instant::now(); }\n",
    )?;
    assert_eq!(check_no_direct_os_clock_or_sleep(&dir.path), Ok(()));

    dir.write(
        "crates/symbiote-adapter-cli/src/lib.rs",
        "pub fn bad() { let _ = std::time::Instant::now(); }\n",
    )?;
    let err = check_no_direct_os_clock_or_sleep(&dir.path).err().unwrap_or_default();
    assert!(err.contains("Instant::now"), "unexpected error: {err}");
    assert!(err.contains("crates/symbiote-adapter-cli/src/lib.rs:1"), "unexpected error: {err}");

    dir.write("crates/symbiote-adapter-cli/src/lib.rs", "pub fn broken(\n")?;
    assert!(check_no_direct_os_clock_or_sleep(&dir.path).is_err());

    // Invalid UTF-8 file fails closed.
    dir.write_bytes("crates/symbiote-adapter-cli/src/lib.rs", &[0xff])?;
    assert!(check_no_direct_os_clock_or_sleep(&dir.path).is_err());

    // Additional AST visitor edge cases: non-matching ::now/::sleep, out-of-line mod,
    // Verbatim impl item, cfg(test) ExprPath attr, and short-circuiting after first violation.
    let clean_edges = concat!(
        "mod external_mod;\n",
        "struct Custom;\n",
        "impl Custom {\n",
        "    fn verbatim_sig_without_body();\n",
        "    fn now() {}\n",
        "    fn sleep() {}\n",
        "}\n",
        "fn ok() {\n",
        "    Custom::now();\n",
        "    Custom::sleep();\n",
        "    let _ = #[cfg(test)] std::time::Instant::now;\n",
        "}\n",
    );
    assert_eq!(find_direct_os_clock_or_sleep(clean_edges)?, None);

    let multi_violations = concat!(
        "fn first() {\n",
        "    let _ = (std::time::Instant::now(), std::time::SystemTime::now());\n",
        "    { let _ = std::time::Instant::now(); }\n",
        "}\n",
        "fn second() { let _ = std::time::Instant::now(); }\n",
        "impl Holder {\n",
        "    fn a() { let _ = std::time::Instant::now(); }\n",
        "    fn b() { let _ = std::time::Instant::now(); }\n",
        "}\n",
    );
    assert!(find_direct_os_clock_or_sleep(multi_violations)?.is_some());

    // Short-circuit within impl methods directly.
    let multi_impl = concat!(
        "impl Holder {\n",
        "    fn a() { let _ = std::time::Instant::now(); }\n",
        "    fn b() { let _ = std::time::Instant::now(); }\n",
        "}\n",
    );
    assert!(find_direct_os_clock_or_sleep(multi_impl)?.is_some());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        // Unreadable crates/ dir hits discover_package_dirs error.
        let locked_crates = TempDir::new("os-clock-locked-crates")?;
        let cdir = locked_crates.path.join("crates");
        fs::create_dir_all(&cdir).map_err(|err| err.to_string())?;
        fs::set_permissions(&cdir, fs::Permissions::from_mode(0o000))
            .map_err(|err| err.to_string())?;
        let res = check_no_direct_os_clock_or_sleep(&locked_crates.path);
        fs::set_permissions(&cdir, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        assert!(res.is_err());

        // Unreadable subdir under src/ hits collect_files error.
        let locked_src = TempDir::new("os-clock-locked-src")?;
        locked_src.write("crates/demo/Cargo.toml", "[package]\nname = \"demo\"\n")?;
        let sub = locked_src.path.join("crates/demo/src/locked");
        fs::create_dir_all(&sub).map_err(|err| err.to_string())?;
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o000))
            .map_err(|err| err.to_string())?;
        let res = check_no_direct_os_clock_or_sleep(&locked_src.path);
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        assert!(res.is_err());
    }

    Ok(())
}
