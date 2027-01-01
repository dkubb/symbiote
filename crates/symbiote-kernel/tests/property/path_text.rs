use std::hash::{DefaultHasher, Hash, Hasher};

use proptest::prelude::*;
use symbiote_kernel::{PathText, PathTextError, is_safe_unicode_line};

enum Role {}
type Path = PathText<Role, 96>;

fn expected_path(text: &str) -> Result<&str, PathTextError> {
    if !(1..=96).contains(&text.len()) {
        return Err(PathTextError::ByteLen { actual: text.len(), max: 96 });
    }
    for (byte_offset, ch) in text.char_indices() {
        if ch == '\u{fffd}' || !is_safe_unicode_line(ch.encode_utf8(&mut [0; 4])) {
            return Err(PathTextError::UnsafeCharacter { byte_offset, ch });
        }
    }
    Ok(text)
}

proptest! {
    /// Bound to `spec/features/kernel.feature` (`@KERNEL-26`).
    #[test]
    fn agrees_with_the_rule_for_any_text(text in any::<String>(), line in "[a-zäß日 /]{0,24}") {
        let oversized = format!("{line}{}", "日".repeat(33));
        let lossy = format!("\t{line}\u{fffd}\0");
        let controlled = format!(" {line}é\u{202e}\u{fffd}\n");
        for text in [text, format!("{line}\n"), line, oversized, lossy, controlled, String::new()] {
            let trimmed = text.trim_ascii();
            let parsed = text.parse::<Path>();
            prop_assert_eq!(parsed.as_ref().map(Path::as_str).map_err(|err| *err), expected_path(trimmed));
            prop_assert_eq!(&Path::try_new(text), &parsed);
            if let Err(err) = parsed {
                match err {
                    PathTextError::ByteLen { actual, max } => {
                        prop_assert_eq!(err.to_string(), format!("byte length {actual} is outside 1..={max}"));
                    }
                    PathTextError::UnsafeCharacter { byte_offset, ch } => {
                        let message = err.to_string();
                        prop_assert!(message.contains("printable characters only"));
                        let position = format!("{ch:?} at byte offset {byte_offset}");
                        prop_assert!(message.contains(&position));
                        prop_assert_eq!(
                            message.contains("stands for bytes that are not valid UTF-8"),
                            ch == '\u{fffd}',
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn traits_agree_with_the_trimmed_text(left in "[a-zäß日]{1,24}", right in "[a-zäß日]{1,24}") {
        let path = Path::try_new(format!("\t/{left}\n"))?;
        let other = Path::try_new(format!("/{right}"))?;
        let text = format!("/{left}");
        let other_text = format!("/{right}");
        prop_assert_eq!(path.as_str(), &text);
        prop_assert_eq!(path.to_string(), text.as_str());
        prop_assert_eq!(format!("{path:?}"), format!("PathText({text:?})"));
        prop_assert_eq!(&path.clone(), &path);
        prop_assert_eq!(path == other, text == other_text);
        prop_assert_eq!(path.cmp(&other), text.cmp(&other_text));
        prop_assert_eq!(path.partial_cmp(&other), text.partial_cmp(&other_text));

        let mut path_hash = DefaultHasher::new();
        path.hash(&mut path_hash);
        let mut text_hash = DefaultHasher::new();
        text.hash(&mut text_hash);
        prop_assert_eq!(path_hash.finish(), text_hash.finish());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn serde_round_trips_only_capped_safe_text(text in "[a-zäß日]{1,24}") {
        let path: Path = serde_json::from_str(&serde_json::to_string(&format!(" \t{text}\n"))?)?;
        prop_assert_eq!(path.as_str(), &text);
        prop_assert_eq!(serde_json::to_string(&path)?, serde_json::to_string(&text)?);
        let padded = serde_json::to_string(&format!("{}{text}", " ".repeat(160 - text.len())))?;
        let padded_path: Path = serde_json::from_str(&padded)?;
        prop_assert_eq!(padded_path.as_str(), text.as_str());
        for bad in [format!("{text}\u{fffd}"), format!("{text}{}", " ".repeat(160)), String::new()] {
            let json = serde_json::to_string(&bad)?;
            let result = serde_json::from_str::<Path>(&json);
            prop_assert!(result.is_err());
        }
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn schema_describes_non_empty_string(text in "[a-zäß日]{1,24}") {
        use schemars::JsonSchema;

        const EXPECTED_PATTERN: &str = concat!(
            "^[\\u0009\\u000a\\u000c\\u000d ]*",
            "[^\\u0000-\\u0020\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd]",
            "(?:[^\\u0000-\\u001f\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd]*",
            "[^\\u0000-\\u0020\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd])?",
            "[\\u0009\\u000a\\u000c\\u000d ]*$",
        );

        prop_assert_eq!(Path::schema_name(), "PathText");
        prop_assert_eq!(Path::schema_id(), "symbiote_kernel::PathText<96>");
        prop_assert_ne!(Path::schema_id(), PathText::<Role, 97>::schema_id());
        prop_assert!(Path::inline_schema());
        let schema = schemars::SchemaGenerator::default().subschema_for::<Path>();
        prop_assert_eq!(
            schema,
            schemars::json_schema!({
                "type": "string",
                "minLength": 1,
                "maxLength": 96,
                "pattern": EXPECTED_PATTERN
            })
        );
        let parsed = Path::try_new(format!("\t{text}\n"))?;
        prop_assert_eq!(parsed.as_str(), text.as_str());
        for bad_ch in ['\0', '\u{0085}', '\u{009f}', '\u{061c}', '\u{200e}', '\u{2028}', '\u{202e}', '\u{2066}', '\u{fffd}'] {
            let bad = format!("{text}{bad_ch}");
            prop_assert!(Path::try_new(bad).is_err());
        }
    }
}
