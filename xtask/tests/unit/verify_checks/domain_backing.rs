use super::*;

#[test]
fn verin_domain_backing_accepts_tightest_unsigned_signed_and_nonzero_domains() -> Result<(), String>
{
    let clean = "\
use core::num::{NonZero, NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroI128, NonZeroU8, NonZeroU16, NonZeroU32, NonZeroU64, NonZeroU128};

#[verin::domain(0..=255)]
pub struct U8Max(u8);

#[verin::domain(0..=65_535)]
pub struct U16Max(u16);

#[verin::domain(0..=4_294_967_295)]
pub struct U32Max(u32);

#[verin::domain(0..=18_446_744_073_709_551_615)]
pub struct U64Max(u64);

#[verin::domain(0..=340_282_366_920_938_463_463_374_607_431_768_211_455)]
pub struct U128Max(u128);

#[verin::domain(1..=255)]
pub struct NzU8(NonZeroU8);

#[verin::domain(1..=65_535)]
pub struct NzU16(NonZero<u16>);

#[verin::domain(1..=100_000)]
pub struct NzU32(core::num::NonZeroU32);

#[verin::domain(1..=9_223_372_036_854_775_807)]
pub struct NzU64(NonZeroU64);

#[verin::domain(1..=340_282_366_920_938_463_463_374_607_431_768_211_455)]
pub struct NzU128(NonZeroU128);

#[verin::domain(-128..=127)]
pub struct Signed8(i8);

#[verin::domain(-1..=200)]
pub struct Signed16Hi(i16);

#[verin::domain(-32_768..=32_767)]
pub struct Signed16(i16);

#[verin::domain(-1..=40_000)]
pub struct Signed32Hi(i32);

#[verin::domain(-2_147_483_648..=2_147_483_647)]
pub struct Signed32(i32);

#[verin::domain(-1..=3_000_000_000)]
pub struct Signed64Hi(i64);

#[verin::domain(-9_223_372_036_854_775_808..=9_223_372_036_854_775_807)]
pub struct Signed64(i64);

#[verin::domain(-1..=10_000_000_000_000_000_000)]
pub struct Signed128Hi(i128);

#[verin::domain(-170_141_183_460_469_231_731_687_303_715_884_105_728..=170_141_183_460_469_231_731_687_303_715_884_105_727)]
pub struct Signed128(i128);

#[verin::domain(-128..=-1)]
pub struct NegNz8(NonZeroI8);

#[verin::domain(-1000..=-1)]
pub struct NegNz16(NonZeroI16);

#[verin::domain(-100_000..=-1)]
pub struct NegNz32(NonZeroI32);

#[verin::domain(-5_000_000_000..=-1)]
pub struct NegNz64(NonZeroI64);

#[verin::domain(-170_141_183_460_469_231_731_687_303_715_884_105_728..=-1)]
pub struct NegNz128(NonZeroI128);

#[verin::domain(-0..=10)]
pub struct NegZeroLo(u8);
";
    assert_eq!(find_verin_domain_backing_violations(clean)?, Vec::new());
    Ok(())
}

#[test]
fn verin_domain_backing_ignores_non_numeric_non_literal_and_test_only_domains() -> Result<(), String>
{
    let ignored = "\
#[verin::domain(bytes(1..=64))]
pub struct TextDomain(String);

#[verin::domain(1..=10)]
pub struct NamedStruct {
    pub x: u64,
}

#[verin::domain(1..=10)]
pub struct EmptyTuple();

#[verin::domain(1..=10)]
pub struct MultiTuple(u64, u64);

#[verin::domain]
pub struct BareAttr(u64);

#[verin::domain(error_copy)]
pub struct NonRangeAttr(u64);

#[verin::domain(MIN..=MAX)]
pub struct NonLitBounds(u64);

#[verin::domain(-NEG_CONST..=10)]
pub struct NegNonLitBound(i64);

#[verin::domain(10..=1)]
pub struct InvertedRange(u64);

#[verin::domain(-1..=-10)]
pub struct InvertedSignedRange(i64);

#[verin::domain(1..=64)]
pub struct NonIntegerTuple(String);

#[verin::domain(1..=64)]
pub struct NonPathTuple(&'static u8);

#[verin::domain(1..=64)]
pub struct QSelfTuple(<Foo as Bar>::Assoc);

#[verin::domain(1..=64)]
pub struct BareNonZeroTuple(NonZero);

#[verin::domain(1..=64)]
pub struct LifetimeNonZeroTuple(NonZero<'static>);

#[verin::domain(1..=64)]
pub struct StringNonZeroTuple(NonZero<String>);

#[verin::domain(1..=64)]
pub struct NestedNonZeroTuple(NonZero<NonZeroU8>);

#[verin::domain(1..10)]
pub struct HalfOpenRange(u64);

#[verin::domain(..=10)]
pub struct OpenStartRange(u64);

#[verin::domain(===)]
pub struct MalformedDomainTokens(u64);

#[verin::domain(-99999999999999999999999999999999999999999999..=1)]
pub struct NegOverflowBound(i128);

#[verin::domain(-340_282_366_920_938_463_463_374_607_431_768_211_455..=1)]
pub struct NegMinI128Overflow(i128);

#[verin::domain(-1..=340_282_366_920_938_463_463_374_607_431_768_211_455)]
pub struct SignedMaxI128Overflow(i128);

#[verin::domain(1..=64)]
pub struct EmptyNonZeroArgs(NonZero<>);

#[verin::model]
pub struct OtherVerinMacro(u64);

#[other::domain(1..=64)]
pub struct UnrelatedTwoSegAttr(u64);

#[other::deep::domain(1..=64)]
pub struct UnrelatedThreeSegAttr(u64);

#[cfg(test)]
mod tests {
    #[verin::domain(1..=10)]
    pub struct AllowedInCfgTest(u64);
}

#[cfg(test)]
#[verin::domain(1..=10)]
pub struct AllowedCfgTestStruct(usize);
";
    assert_eq!(find_verin_domain_backing_violations(ignored)?, Vec::new());
    assert!(find_verin_domain_backing_violations("struct Broken(").is_err());
    Ok(())
}

#[test]
fn verin_domain_backing_rejects_over_wide_usize_and_non_nonzero_backings() -> Result<(), String> {
    let cases: &[(&str, &str, &str, &str)] = &[
        ("#[verin::domain(1..=65_535)]\npub struct PlaceId(u16);", "PlaceId", "u16", "NonZeroU16"),
        ("#[verin::domain(0..=65_535)]\npub struct CausalDepth(u32);", "CausalDepth", "u32", "u16"),
        (
            "#[verin::domain(1..=10_000)]\npub struct MaxTicks(NonZeroUsize);",
            "MaxTicks",
            "NonZeroUsize",
            "NonZeroU16",
        ),
        (
            "#[verin::domain(0..=1_000_000)]\npub struct EventCount(usize);",
            "EventCount",
            "usize",
            "u32",
        ),
        (
            "#[verin::domain(1..=60_000)]\npub struct PollMs(NonZeroU64);",
            "PollMs",
            "NonZeroU64",
            "NonZeroU16",
        ),
        (
            "#[verin::domain(1..=16)]\npub struct Attempts(NonZero<u16>);",
            "Attempts",
            "NonZeroU16",
            "NonZeroU8",
        ),
        (
            "#[verin::domain(1..=16)]\npub struct PtrNz(NonZero<usize>);",
            "PtrNz",
            "NonZeroUsize",
            "NonZeroU8",
        ),
        (
            "#[verin::domain(1..=10)]\npub struct NzU8Wrap(NonZero<u8>);\n#[verin::domain(0..=10)]\npub struct NzU32Wrap(NonZero<u32>);",
            "NzU32Wrap",
            "NonZeroU32",
            "u8",
        ),
        (
            "#[verin::domain(0..=10)]\npub struct NzU64Wrap(NonZero<u64>);",
            "NzU64Wrap",
            "NonZeroU64",
            "u8",
        ),
        (
            "#[verin::domain(0..=10)]\npub struct NzU128Wrap(NonZero<u128>);",
            "NzU128Wrap",
            "NonZeroU128",
            "u8",
        ),
    ];

    assert_single_backing_violations(cases)
}

fn assert_single_backing_violations(cases: &[(&str, &str, &str, &str)]) -> Result<(), String> {
    for &(src, expected_name, expected_actual, expected_target) in cases {
        let violations = find_verin_domain_backing_violations(src)?;
        assert_eq!(
            violations.len(),
            1,
            "expected exactly 1 violation for `{src}`, got `{violations:?}`"
        );
        let first = &violations[0];
        assert_eq!(first.struct_name, expected_name);
        assert_eq!(first.actual, expected_actual);
        assert_eq!(first.expected, expected_target);
    }
    Ok(())
}

#[test]
fn verin_domain_backing_rejects_signed_and_imported_macro_violations() -> Result<(), String> {
    let cases: &[(&str, &str, &str, &str)] = &[
        ("#[verin::domain(-10..=-1)]\npub struct NegWide(i16);", "NegWide", "i16", "NonZeroI8"),
        (
            "#[verin::domain(-10..=-1)]\npub struct NegIsize(isize);",
            "NegIsize",
            "isize",
            "NonZeroI8",
        ),
        (
            "#[verin::domain(-10..=-1)]\npub struct NegNzIsize(NonZero<isize>);",
            "NegNzIsize",
            "NonZeroIsize",
            "NonZeroI8",
        ),
        (
            "#[verin::domain(-10..=-1)]\npub struct DirectNzIsize(NonZeroIsize);",
            "DirectNzIsize",
            "NonZeroIsize",
            "NonZeroI8",
        ),
        (
            "#[verin::domain(1..=10)]\npub struct SignedCarrier(NonZero<i8>);",
            "SignedCarrier",
            "NonZeroI8",
            "NonZeroU8",
        ),
        (
            "#[verin::domain(1..=10)]\npub struct NzI16(NonZero<i16>);",
            "NzI16",
            "NonZeroI16",
            "NonZeroU8",
        ),
        (
            "#[verin::domain(1..=10)]\npub struct NzI32(NonZero<i32>);",
            "NzI32",
            "NonZeroI32",
            "NonZeroU8",
        ),
        (
            "#[verin::domain(1..=10)]\npub struct NzI64(NonZero<i64>);",
            "NzI64",
            "NonZeroI64",
            "NonZeroU8",
        ),
        (
            "#[verin::domain(1..=10)]\npub struct NzI128(NonZero<i128>);",
            "NzI128",
            "NonZeroI128",
            "NonZeroU8",
        ),
        (
            "use verin::domain;\n#[domain(1..=64)]\npub struct ImportedMacro(u8);",
            "ImportedMacro",
            "u8",
            "NonZeroU8",
        ),
        (
            "use verin as v;\nmod sub {\n    #[v::domain(1..=64)]\n    pub struct AliasedMod(u16);\n}",
            "AliasedMod",
            "u16",
            "NonZeroU8",
        ),
        (
            "use verin::*;\n#[domain(1..=64, error_copy)]\npub struct GlobImport(u8);",
            "GlobImport",
            "u8",
            "NonZeroU8",
        ),
    ];

    assert_single_backing_violations(cases)
}

#[test]
fn verin_domain_backing_check_scans_crates_apps_and_xtask_and_passes_real_repo()
-> Result<(), String> {
    let empty_dir = TempDir::new("domain-backing-empty")?;
    check_verin_domain_backing(&empty_dir.path)?;

    let dir = TempDir::new("domain-backing-ratchet")?;
    dir.write("crates/no-src/Cargo.toml", "[package]\nname = \"no-src\"\nversion = \"0.0.0\"\n")?;
    dir.write("crates/demo/Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.0.0\"\n")?;
    dir.write(
        "crates/demo/src/lib.rs",
        "#[verin::domain(1..=64)]\npub struct Good(core::num::NonZeroU8);\n",
    )?;
    dir.write("crates/demo/src/README.txt", "#[verin::domain(1..=64)] pub struct Ignored(u64);\n")?;
    dir.write("apps/app/Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.0.0\"\n")?;
    dir.write("apps/app/src/lib.rs", "#[verin::domain(0..=100)]\npub struct Pct(u8);\n")?;
    dir.write("xtask/src/lib.rs", "#[verin::domain(1..=10)]\npub struct Trials(NonZeroU8);\n")?;
    check_verin_domain_backing(&dir.path)?;

    dir.write("xtask/src/bad.rs", "#[verin::domain(1..=10)]\npub struct Wide(NonZeroU16);\n")?;
    let Err(err) = check_verin_domain_backing(&dir.path) else {
        return Err("expected check_verin_domain_backing to reject Wide(NonZeroU16)".to_owned());
    };
    assert!(err.contains("Wide"), "unexpected error: {err}");
    assert!(err.contains("NonZeroU16"), "unexpected error: {err}");
    assert!(err.contains("NonZeroU8"), "unexpected error: {err}");

    dir.write("xtask/src/bad.rs", "pub struct Broken(")?;
    let Err(parse_err) = check_verin_domain_backing(&dir.path) else {
        return Err("expected syntax error to fail check_verin_domain_backing".to_owned());
    };
    assert!(parse_err.contains("failed to parse"), "unexpected error: {parse_err}");

    fs::write(dir.path.join("xtask/src/bad.rs"), [0xffu8, 0xfe])
        .map_err(|err| format!("failed to write invalid utf-8 test file: {err}"))?;
    let Err(read_err) = check_verin_domain_backing(&dir.path) else {
        return Err("expected invalid UTF-8 file to fail check_verin_domain_backing".to_owned());
    };
    assert!(read_err.contains("failed to read"), "unexpected error: {read_err}");

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("xtask manifest must live under repo root")?;
    check_verin_domain_backing(repo_root)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        // Unreadable crates/ dir hits discover_package_dirs error propagation.
        let locked_crates = TempDir::new("domain-backing-locked-crates")?;
        let crates_dir = locked_crates.path.join("crates");
        fs::create_dir_all(&crates_dir).map_err(|err| err.to_string())?;
        fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o000))
            .map_err(|err| err.to_string())?;
        let res = check_verin_domain_backing(&locked_crates.path);
        fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        assert!(res.is_err());

        // Unreadable subdir under src/ hits collect_files error propagation.
        let locked_src = TempDir::new("domain-backing-locked-src")?;
        locked_src.write("crates/demo/Cargo.toml", "[package]\nname = \"demo\"\n")?;
        let sub = locked_src.path.join("crates/demo/src/locked");
        fs::create_dir_all(&sub).map_err(|err| err.to_string())?;
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o000))
            .map_err(|err| err.to_string())?;
        let res = check_verin_domain_backing(&locked_src.path);
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        assert!(res.is_err());
    }

    Ok(())
}
