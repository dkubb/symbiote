use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{check_verin_domain_backing, find_verin_domain_backing_violations};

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
            let path = base.join(format!("symbiote-prop-domain-{label}-{pid}-{id}"));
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

fn expected_unsigned_oracle(lo: u128, hi: u128) -> &'static str {
    let nz = lo >= 1;
    if hi <= u128::from(u8::MAX) {
        if nz { "NonZeroU8" } else { "u8" }
    } else if hi <= u128::from(u16::MAX) {
        if nz { "NonZeroU16" } else { "u16" }
    } else if hi <= u128::from(u32::MAX) {
        if nz { "NonZeroU32" } else { "u32" }
    } else if hi <= u128::from(u64::MAX) {
        if nz { "NonZeroU64" } else { "u64" }
    } else if nz {
        "NonZeroU128"
    } else {
        "u128"
    }
}

fn expected_signed_oracle(lo: i128, hi: i128) -> &'static str {
    let nz = hi < 0;
    if lo >= i128::from(i8::MIN) && hi <= i128::from(i8::MAX) {
        if nz { "NonZeroI8" } else { "i8" }
    } else if lo >= i128::from(i16::MIN) && hi <= i128::from(i16::MAX) {
        if nz { "NonZeroI16" } else { "i16" }
    } else if lo >= i128::from(i32::MIN) && hi <= i128::from(i32::MAX) {
        if nz { "NonZeroI32" } else { "i32" }
    } else if lo >= i128::from(i64::MIN) && hi <= i128::from(i64::MAX) {
        if nz { "NonZeroI64" } else { "i64" }
    } else if nz {
        "NonZeroI128"
    } else {
        "i128"
    }
}

fn unsigned_tier_matrix(delta: u8) -> [(u128, u128); 10] {
    let d = u128::from(delta);
    [
        (0, u128::from(u8::MAX) - d),
        (1, u128::from(u8::MAX) - d),
        (0, u128::from(u16::MAX) - d),
        (1, u128::from(u16::MAX) - d),
        (0, u128::from(u32::MAX) - d),
        (1, u128::from(u32::MAX) - d),
        (0, u128::from(u64::MAX) - d),
        (1, u128::from(u64::MAX) - d),
        (0, u128::MAX - d),
        (1, u128::MAX - d),
    ]
}

fn signed_tier_matrix(delta: i8) -> [(i128, i128); 14] {
    let d = i128::from(delta.unsigned_abs());
    [
        (i128::from(i8::MIN) + d, -1),
        (i128::from(i8::MIN) + d, i128::from(i8::MAX) - d),
        (-1000 - d, -1),
        (-1, 200 + d),
        (i128::from(i16::MIN) + d, i128::from(i16::MAX) - d),
        (-100_000 - d, -1),
        (-1, 40_000 + d),
        (i128::from(i32::MIN) + d, i128::from(i32::MAX) - d),
        (-5_000_000_000 - d, -1),
        (-1, 3_000_000_000 + d),
        (i128::from(i64::MIN) + d, i128::from(i64::MAX) - d),
        (i128::MIN + d, -1),
        (-1, 10_000_000_000_000_000_000 + d),
        (i128::MIN, i128::MAX - d),
    ]
}

fn all_backing_spellings() -> &'static [(&'static str, &'static str)] {
    &[
        ("u8", "u8"),
        ("u16", "u16"),
        ("u32", "u32"),
        ("u64", "u64"),
        ("u128", "u128"),
        ("usize", "usize"),
        ("i8", "i8"),
        ("i16", "i16"),
        ("i32", "i32"),
        ("i64", "i64"),
        ("i128", "i128"),
        ("isize", "isize"),
        ("NonZeroU8", "NonZeroU8"),
        ("NonZeroU16", "NonZeroU16"),
        ("NonZeroU32", "NonZeroU32"),
        ("NonZeroU64", "NonZeroU64"),
        ("NonZeroU128", "NonZeroU128"),
        ("NonZeroUsize", "NonZeroUsize"),
        ("NonZeroI8", "NonZeroI8"),
        ("NonZeroI16", "NonZeroI16"),
        ("NonZeroI32", "NonZeroI32"),
        ("NonZeroI64", "NonZeroI64"),
        ("NonZeroI128", "NonZeroI128"),
        ("NonZeroIsize", "NonZeroIsize"),
        ("NonZero<u8>", "NonZeroU8"),
        ("NonZero<u16>", "NonZeroU16"),
        ("NonZero<u32>", "NonZeroU32"),
        ("NonZero<u64>", "NonZeroU64"),
        ("NonZero<u128>", "NonZeroU128"),
        ("NonZero<usize>", "NonZeroUsize"),
        ("NonZero<i8>", "NonZeroI8"),
        ("NonZero<i16>", "NonZeroI16"),
        ("NonZero<i32>", "NonZeroI32"),
        ("NonZero<i64>", "NonZeroI64"),
        ("NonZero<i128>", "NonZeroI128"),
        ("NonZero<isize>", "NonZeroIsize"),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn unsigned_ranges_accept_only_tightest_oracle_backing(delta in 0u8..50) {
        for (lo, hi) in unsigned_tier_matrix(delta) {
            let expected = expected_unsigned_oracle(lo, hi);
            for &(spelling, normalized) in all_backing_spellings() {
                let src = format!("#[verin::domain({lo}..={hi})]\npub struct Val({spelling});\n");
                let violations =
                    find_verin_domain_backing_violations(&src).map_err(TestCaseError::fail)?;
                if normalized == expected {
                    prop_assert!(violations.is_empty());
                } else {
                    prop_assert_eq!(violations.len(), 1);
                    prop_assert_eq!(violations[0].actual, normalized);
                    prop_assert_eq!(violations[0].expected, expected);
                    prop_assert_eq!(violations[0].range.as_str(), format!("{lo}..={hi}"));
                }
            }
        }
    }

    #[test]
    fn signed_ranges_accept_only_tightest_oracle_backing(delta in -20i8..20) {
        for (lo, hi) in signed_tier_matrix(delta) {
            let expected = expected_signed_oracle(lo, hi);
            for &(spelling, normalized) in all_backing_spellings() {
                let src = format!("#[verin::domain({lo}..={hi})]\npub struct Val({spelling});\n");
                let violations =
                    find_verin_domain_backing_violations(&src).map_err(TestCaseError::fail)?;
                if normalized == expected {
                    prop_assert!(violations.is_empty());
                } else {
                    prop_assert_eq!(violations.len(), 1);
                    prop_assert_eq!(violations[0].actual, normalized);
                    prop_assert_eq!(violations[0].expected, expected);
                    prop_assert_eq!(violations[0].range.as_str(), format!("{lo}..={hi}"));
                }
            }
        }
    }

    #[test]
    fn import_scopes_and_non_applicable_forms_preserve_soundness(
        alias in "al_[a-z]{3,6}",
    ) {
        let modes = [
            (format!("use verin as {alias};"), format!("#[{alias}::domain(1..=16)]")),
            (format!("use verin::domain as {alias};"), format!("#[{alias}(1..=16)]")),
            ("use verin::*;".to_owned(), "#[domain(1..=16, error_copy)]".to_owned()),
            ("use other::thing;".to_owned(), "#[verin::domain(1..=16)]".to_owned()),
        ];
        for (header, attr) in modes {
            let src = format!(
                "{header}\n\
                #[cfg(test)] use verin::domain as ignored_test;\n\
                mod sub {{\n\
                    {attr}\n\
                    pub struct Wide(u16);\n\
                }}\n\
                mod ext_mod;\n"
            );
            let violations = find_verin_domain_backing_violations(&src)
                .map_err(TestCaseError::fail)?;
            prop_assert_eq!(violations.len(), 1);
            prop_assert_eq!(violations[0].struct_name.as_str(), "Wide");
            prop_assert_eq!(violations[0].expected, "NonZeroU8");
        }

        let ignored = concat!(
            "#[verin::domain(-0..=10)] pub struct NegZero(u8);\n",
            "#[verin::domain(bytes(1..=64))] pub struct Text(String);\n",
            "#[verin::domain(1..=10)] pub struct Named { x: u64 }\n",
            "#[verin::domain(1..=10)] pub struct Empty();\n",
            "#[verin::domain(1..=10)] pub struct Pair(u64, u64);\n",
            "#[verin::domain] pub struct Bare(u64);\n",
            "#[verin::domain(error_copy)] pub struct NonRange(u64);\n",
            "#[verin::domain(MIN..=MAX)] pub struct NonLit(u64);\n",
            "#[verin::domain(-NEG..=10)] pub struct NegNonLit(i64);\n",
            "#[verin::domain(10..=1)] pub struct InvU(u64);\n",
            "#[verin::domain(-1..=-10)] pub struct InvS(i64);\n",
            "#[verin::domain(1..=64)] pub struct Str(String);\n",
            "#[verin::domain(1..=64)] pub struct Ref(&'static u8);\n",
            "#[verin::domain(1..=64)] pub struct QS(<A as B>::C);\n",
            "#[verin::domain(1..=64)] pub struct BareNz(NonZero);\n",
            "#[verin::domain(1..=64)] pub struct LtNz(NonZero<'static>);\n",
            "#[verin::domain(1..=64)] pub struct EmptyNz(NonZero<>);\n",
            "#[verin::domain(1..=64)] pub struct StrNz(NonZero<String>);\n",
            "#[verin::domain(1..=64)] pub struct NestNz(NonZero<NonZeroU8>);\n",
            "#[verin::domain(1..10)] pub struct Half(u64);\n",
            "#[verin::domain(..=10)] pub struct Open(u64);\n",
            "#[verin::domain(===)] pub struct Bad(u64);\n",
            "#[verin::domain(-99999999999999999999999999999999999999999999..=1)] pub struct Over1(i128);\n",
            "#[verin::domain(-340_282_366_920_938_463_463_374_607_431_768_211_455..=1)] pub struct Over2(i128);\n",
            "#[verin::domain(-1..=340_282_366_920_938_463_463_374_607_431_768_211_455)] pub struct Over3(i128);\n",
            "#[verin::model] pub struct Model(u64);\n",
            "#[other::domain(1..=64)] pub struct Other2(u64);\n",
            "#[a::b::domain(1..=64)] pub struct Other3(u64);\n",
            "#[cfg(test)] mod t { #[verin::domain(1..=10)] pub struct InMod(u64); }\n",
            "#[cfg(test)] #[verin::domain(1..=10)] pub struct InStruct(usize);\n",
        );
        prop_assert_eq!(find_verin_domain_backing_violations(ignored), Ok(Vec::new()));
        let syntax_err = find_verin_domain_backing_violations("struct Broken(").is_err();
        prop_assert!(syntax_err);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn repo_scan_checks_crates_apps_xtask_and_fails_closed_on_errors(
        pkg in "[a-z]{3,6}",
    ) {
        let empty = PropTempDir::new("empty")?;
        prop_assert_eq!(check_verin_domain_backing(&empty.path), Ok(()));

        let dir = PropTempDir::new("repo")?;
        dir.write("crates/no-src/Cargo.toml", "[package]\nname = \"no-src\"\n")?;
        dir.write(&format!("crates/{pkg}/Cargo.toml"), &format!("[package]\nname = \"{pkg}\"\n"))?;
        dir.write(&format!("crates/{pkg}/src/lib.rs"), "#[verin::domain(1..=64)]\npub struct Ok(NonZeroU8);\n")?;
        dir.write(&format!("crates/{pkg}/src/note.txt"), "#[verin::domain(1..=64)] pub struct Ign(u64);\n")?;
        dir.write("apps/app/Cargo.toml", "[package]\nname = \"app\"\n")?;
        dir.write("apps/app/src/lib.rs", "#[verin::domain(0..=100)]\npub struct Pct(u8);\n")?;
        dir.write("xtask/src/lib.rs", "#[verin::domain(1..=10)]\npub struct N(NonZeroU8);\n")?;
        prop_assert_eq!(check_verin_domain_backing(&dir.path), Ok(()));

        dir.write("xtask/src/bad.rs", "#[verin::domain(1..=10)]\npub struct Wide(NonZeroU16);\n")?;
        let bad_err = check_verin_domain_backing(&dir.path).err().unwrap_or_default();
        let has_fields = bad_err.contains("Wide")
            && bad_err.contains("NonZeroU16")
            && bad_err.contains("NonZeroU8");
        prop_assert!(has_fields);

        dir.write("xtask/src/bad.rs", "pub struct Broken(")?;
        let parse_err = check_verin_domain_backing(&dir.path).is_err();
        prop_assert!(parse_err);

        dir.write_bytes("xtask/src/bad.rs", &[0xff, 0xfe])?;
        let read_err = check_verin_domain_backing(&dir.path).is_err();
        prop_assert!(read_err);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let locked_crates = PropTempDir::new("locked-crates")?;
            let cdir = locked_crates.path.join("crates");
            fs::create_dir_all(&cdir).map_err(|e| TestCaseError::fail(e.to_string()))?;
            fs::set_permissions(&cdir, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let res_err = check_verin_domain_backing(&locked_crates.path).is_err();
            drop(fs::set_permissions(&cdir, fs::Permissions::from_mode(0o755)));
            prop_assert!(res_err);

            let locked_src = PropTempDir::new("locked-src")?;
            locked_src.write(
                &format!("crates/{pkg}/Cargo.toml"),
                &format!("[package]\nname = \"{pkg}\"\n"),
            )?;
            let sub = locked_src.path.join(format!("crates/{pkg}/src/locked"));
            fs::create_dir_all(&sub).map_err(|e| TestCaseError::fail(e.to_string()))?;
            fs::set_permissions(&sub, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let src_err = check_verin_domain_backing(&locked_src.path).is_err();
            drop(fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)));
            prop_assert!(src_err);
        }
    }
}
