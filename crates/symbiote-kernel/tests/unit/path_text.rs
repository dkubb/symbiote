use std::cmp::Ordering;
use std::hash::{DefaultHasher, Hash, Hasher};

use symbiote_kernel::{PathText, PathTextError};

enum Role {}
type Path = PathText<Role, 24>;

/// Bound to `spec/features/kernel.feature` (`@KERNEL-26`).
#[test]
fn accepts_and_trims_unicode_paths() -> Result<(), PathTextError> {
    fn requires_send_sync<T: Send + Sync>() {}
    requires_send_sync::<PathText<std::rc::Rc<Role>, 24>>();

    let text = "/work/Müller/計画";
    let path = Path::try_new(format!(" \t{text}\r\n"))?;
    assert_eq!(path.as_str(), text);
    assert_eq!(path.to_string(), text);
    assert_eq!(format!("{path:?}"), format!("PathText({text:?})"));
    assert_eq!(path.clone(), path);
    assert_eq!(Path::try_new(format!("{text} "))?.as_str(), text);

    let other: Path = "/work/夜".parse()?;
    assert_ne!(path, other);
    assert_eq!(path.cmp(&other), Ordering::Less);
    assert_eq!(path.partial_cmp(&other), Some(Ordering::Less));

    let mut path_hash = DefaultHasher::new();
    path.hash(&mut path_hash);
    let mut text_hash = DefaultHasher::new();
    text.hash(&mut text_hash);
    assert_eq!(path_hash.finish(), text_hash.finish());
    Ok(())
}

#[test]
fn reports_the_byte_length_after_trimming() -> Result<(), PathTextError> {
    let limit = "é".repeat(12);
    assert_eq!(Path::try_new(format!(" \t{limit}\n"))?.as_str(), limit);
    assert_eq!(Path::try_new(" \n".to_owned()), Err(PathTextError::ByteLen { actual: 0, max: 24 }));
    assert_eq!(
        format!(" {limit}a ").parse::<Path>(),
        Err(PathTextError::ByteLen { actual: 25, max: 24 })
    );
    assert_eq!(
        PathText::<Role, 0>::try_new("a".to_owned()),
        Err(PathTextError::ByteLen { actual: 1, max: 0 }),
    );
    assert_eq!(
        PathText::<Role, 1>::try_new("a\0".to_owned()),
        Err(PathTextError::ByteLen { actual: 2, max: 1 }),
    );
    assert_eq!(
        PathTextError::ByteLen { actual: 3, max: 2 }.to_string(),
        "byte length 3 is outside 1..=2",
    );
    Ok(())
}

#[test]
fn rejects_disallowed_characters_and_names_the_reason() {
    for (ch, escaped) in [
        ('\0', "'\\0'"),
        ('\n', "'\\n'"),
        ('\u{85}', "'\\u{85}'"),
        ('\u{2028}', "'\\u{2028}'"),
        ('\u{202e}', "'\\u{202e}'"),
    ] {
        let bad = format!("\t /é{ch}日\u{fffd}\r\n");
        let err = PathTextError::UnsafeCharacter { byte_offset: 3, ch };
        assert_eq!(Path::try_new(bad.clone()), Err(err), "{bad:?}");
        assert_eq!(
            err.to_string(),
            format!(
                "Disallowed character {escaped} at byte offset 3. Use printable characters only."
            ),
        );
    }
    let err = PathTextError::UnsafeCharacter { byte_offset: 10, ch: '\u{fffd}' };
    assert_eq!(
        Path::try_new(String::from_utf8_lossy(b"/tmp/repo-\xff/.git").into_owned()),
        Err(err),
    );
    assert_eq!(
        Path::try_new(" \u{fffd}a\nb".to_owned()),
        Err(PathTextError::UnsafeCharacter { byte_offset: 0, ch: '\u{fffd}' })
    );
    assert_eq!(
        err.to_string(),
        "Disallowed character '�' at byte offset 10. Use printable characters only. The replacement character stands for bytes that are not valid UTF-8.",
    );
}

#[cfg(feature = "serde")]
#[test]
fn reads_and_writes_capped_string_values() -> Result<(), serde_json::Error> {
    let path: Path = serde_json::from_str(r#"" \t/Müller \n""#)?;
    assert_eq!(path.as_str(), "/Müller");
    assert_eq!(serde_json::to_string(&path)?, r#""/Müller""#);
    assert_eq!(
        serde_json::from_str::<Path>(r#""a\u0000b""#).err().map(|err| err.to_string()).as_deref(),
        Some("Disallowed character '\\0' at byte offset 1. Use printable characters only."),
    );
    assert!(serde_json::from_str::<Path>("123").is_err());
    let limit = "é".repeat(12);
    let padded = serde_json::to_string(&format!("{}{limit}\n", " ".repeat(63)))?;
    assert_eq!(serde_json::from_str::<Path>(&padded)?.as_str(), limit);
    let over_cap = serde_json::to_string(&format!("{}{limit}\n", " ".repeat(64)))?;
    assert!(serde_json::from_str::<Path>(&over_cap).is_err());
    assert!(serde_json::from_str::<Path>(&format!("\"{limit}a\"")).is_err());
    Ok(())
}

#[cfg(feature = "schemars")]
#[test]
fn describes_an_inline_non_empty_string() {
    use schemars::JsonSchema;

    const EXPECTED_PATTERN: &str = concat!(
        "^[\\u0009\\u000a\\u000c\\u000d ]*",
        "[^\\u0000-\\u0020\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd]",
        "(?:[^\\u0000-\\u001f\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd]*",
        "[^\\u0000-\\u0020\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd])?",
        "[\\u0009\\u000a\\u000c\\u000d ]*$",
    );

    assert_eq!(Path::schema_name(), "PathText");
    assert_eq!(Path::schema_id(), "symbiote_kernel::PathText<24>");
    assert_ne!(Path::schema_id(), PathText::<Role, 25>::schema_id());
    assert!(Path::inline_schema());
    assert_eq!(
        schemars::SchemaGenerator::default().subschema_for::<Path>(),
        schemars::json_schema!({
            "type": "string",
            "minLength": 1,
            "maxLength": 24,
            "pattern": EXPECTED_PATTERN
        }),
    );

    // Parity witnesses between schema pattern exclusions and PathText construction.
    assert_eq!(
        Path::try_new("\t/bin/sh\n".to_owned()).ok().as_ref().map(Path::as_str),
        Some("/bin/sh")
    );
    for disallowed in [
        " \t\n\r\x0c ",
        "/bin/a\0b",
        "/bin/a\u{0085}b",
        "/bin/a\u{009f}b",
        "/bin/a\u{061c}b",
        "/bin/a\u{200e}b",
        "/bin/a\u{2028}b",
        "/bin/a\u{202e}b",
        "/bin/a\u{2066}b",
        "/bin/a\u{fffd}b",
    ] {
        assert!(Path::try_new(disallowed.to_owned()).is_err(), "{disallowed:?}");
    }
}
