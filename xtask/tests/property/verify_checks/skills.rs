use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    SkillFrontmatter, check_skills_artifacts, extract_relative_markdown_links,
    normalize_relative_link_target, parse_skill_frontmatter, skill_dir_name, validate_skill_subdir,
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
            let path = base.join(format!("symbiote-prop-skills-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(format!("create_dir failed: {err}")),
            }
        }
        Err("exhausted temp dir attempts".to_owned())
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> Result<(), String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| format!("create_dir_all failed: {err}"))?;
        }
        fs::write(&target, bytes).map_err(|err| format!("write failed: {err}"))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

proptest! {
    #[test]
    fn parse_skill_frontmatter_round_trips_valid_and_rejects_malformed(
        slug in "[a-z0-9]{1,10}",
        desc in "[a-zA-Z0-9 ]{1,24}",
    ) {
        let name = format!("symbiote-{slug}");
        let desc_trimmed = desc.trim();
        prop_assume!(!desc_trimmed.is_empty());

        let valid = format!("---\nname: {name}\ndescription: \"{desc_trimmed}\"\n---\n# Body\n");
        let parsed = parse_skill_frontmatter(&valid);
        prop_assert_eq!(
            parsed,
            Ok(SkillFrontmatter { name: name.clone(), description: desc_trimmed.to_owned() })
        );

        let no_open = format!("name: {name}\ndescription: ok\n---\n");
        prop_assert!(parse_skill_frontmatter(&no_open).is_err());

        let no_close = format!("---\nname: {name}\ndescription: ok\n");
        prop_assert!(parse_skill_frontmatter(&no_close).is_err());

        let bad_yaml = "---\nname: [unclosed\n---\n";
        prop_assert!(parse_skill_frontmatter(bad_yaml).is_err());

        let not_mapping = "---\n- a\n- b\n---\n";
        prop_assert!(parse_skill_frontmatter(not_mapping).is_err());

        let missing_name = "---\nname: \"   \"\ndescription: ok\n---\n";
        prop_assert!(parse_skill_frontmatter(missing_name).is_err());

        let missing_desc = format!("---\nname: {name}\ndescription: \"\"\n---\n");
        prop_assert!(parse_skill_frontmatter(&missing_desc).is_err());
    }

    #[test]
    fn extract_relative_markdown_links_skips_fences_inline_code_externals_and_fragments(
        rel_a in "[a-z]{1,8}\\.md",
        rel_b in "[a-z]{1,8}\\.md",
        frag in "[a-z]{1,8}",
        query in "[a-z]{1,6}",
        fence in prop_oneof![Just("```"), Just("~~~")],
    ) {
        let md = format!(
            "Line 1 [ok]({rel_a}#{frag} \"title\") and `[ignored](nope.md)` and [ext](https://example.com) and [frag](#{frag})\n\
             {fence}md\n\
             [in-fence](ignored2.md)\n\
             {fence}\n\
             Line 5 [angled](<{rel_b}?{query}>) [empty]() [onlyq](?{query}) [emptyangle](<>)\n"
        );
        let links = extract_relative_markdown_links(&md);
        prop_assert_eq!(links, vec![(1, rel_a), (5, rel_b)]);

        prop_assert_eq!(normalize_relative_link_target("   "), None);
        prop_assert_eq!(normalize_relative_link_target("mailto:a@b.com"), None);
        prop_assert_eq!(normalize_relative_link_target("file:///tmp/a"), None);
        prop_assert_eq!(normalize_relative_link_target("?just-query"), None);
    }

    #[test]
    fn skill_dir_name_rejects_paths_without_terminal_name(seg in "[a-z0-9-]{1,10}") {
        let good = PathBuf::from(format!("skills/symbiote-{seg}"));
        let expected = format!("symbiote-{seg}");
        prop_assert_eq!(skill_dir_name(&good), Ok(expected.as_str()));
        prop_assert!(skill_dir_name(Path::new("/")).is_err());
        prop_assert!(skill_dir_name(Path::new("..")).is_err());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn check_skills_artifacts_validates_tree_readme_and_links(
        slug in "[a-z0-9]{2,8}",
        has_readme in any::<bool>(),
    ) {
        let dir = PropTempDir::new("tree").map_err(TestCaseError::fail)?;
        let skill_name = format!("symbiote-{slug}");

        // Missing skills/ fails closed.
        let missing_dir = check_skills_artifacts(&dir.path);
        prop_assert!(missing_dir.is_err());

        // Valid skill with relative link + non-md file in skills/.
        dir.write("skills/extra.txt", b"ignored\n").map_err(TestCaseError::fail)?;
        dir.write(
            &format!("skills/{skill_name}/references/guide.md"),
            b"# Guide\n",
        )
        .map_err(TestCaseError::fail)?;
        dir.write(
            &format!("skills/{skill_name}/SKILL.md"),
            format!(
                "---\nname: {skill_name}\ndescription: Valid skill.\n---\nSee [guide](references/guide.md).\n"
            )
            .as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        if has_readme {
            dir.write(
                "skills/README.md",
                format!("# Skills\n- [{skill_name}]({skill_name}/SKILL.md)\n").as_bytes(),
            )
            .map_err(TestCaseError::fail)?;
        }

        let valid_res = check_skills_artifacts(&dir.path);
        prop_assert!(valid_res.is_ok());

        // Broken relative link fails.
        dir.write(
            &format!("skills/{skill_name}/SKILL.md"),
            format!(
                "---\nname: {skill_name}\ndescription: Valid skill.\n---\nSee [missing](references/nope.md).\n"
            )
            .as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        let broken_link = check_skills_artifacts(&dir.path);
        prop_assert!(broken_link.is_err());

        // Unreadable markdown file fails.
        dir.write(&format!("skills/{skill_name}/references/guide.md"), &[0xff, 0xfe])
            .map_err(TestCaseError::fail)?;
        dir.write(
            &format!("skills/{skill_name}/SKILL.md"),
            format!("---\nname: {skill_name}\ndescription: Valid skill.\n---\nOk.\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        let bad_md = check_skills_artifacts(&dir.path);
        prop_assert!(bad_md.is_err());

        // Unreadable README fails when present.
        dir.write("skills/README.md", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        let bad_readme = check_skills_artifacts(&dir.path);
        prop_assert!(bad_readme.is_err());
        drop(fs::remove_file(dir.path.join("skills/README.md")));
        dir.write(&format!("skills/{skill_name}/references/guide.md"), b"# Guide\n")
            .map_err(TestCaseError::fail)?;

        // Invalid skill directory propagates through check_skills_artifacts.
        let bad_sub = dir.path.join("skills/InvalidDir");
        fs::create_dir_all(&bad_sub).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let bad_sub_res = check_skills_artifacts(&dir.path);
        drop(fs::remove_dir_all(&bad_sub));
        prop_assert!(bad_sub_res.is_err());

        // Unreadable skills/ and unreadable nested subdir fail closed.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let nested = dir.path.join(format!("skills/{skill_name}/locked"));
            fs::create_dir_all(&nested).map_err(|e| TestCaseError::fail(e.to_string()))?;
            let orig_nested = fs::metadata(&nested)
                .map_err(|e| TestCaseError::fail(e.to_string()))?
                .permissions();
            fs::set_permissions(&nested, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let nested_err = check_skills_artifacts(&dir.path);
            fs::set_permissions(&nested, orig_nested)
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            drop(fs::remove_dir_all(&nested));
            prop_assert!(nested_err.is_err());

            let skills_root = dir.path.join("skills");
            let orig_root = fs::metadata(&skills_root)
                .map_err(|e| TestCaseError::fail(e.to_string()))?
                .permissions();
            fs::set_permissions(&skills_root, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let root_err = check_skills_artifacts(&dir.path);
            fs::set_permissions(&skills_root, orig_root)
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            prop_assert!(root_err.is_err());
        }
    }

    #[test]
    fn validate_skill_subdir_enforces_naming_frontmatter_and_readme_index(
        slug in "[a-z0-9]{2,8}",
        other_slug in "[a-z0-9]{2,8}",
    ) {
        prop_assume!(slug != other_slug);
        let dir = PropTempDir::new("subdir").map_err(TestCaseError::fail)?;
        let readme_path = dir.path.join("skills/README.md");

        // Path without terminal file_name fails.
        prop_assert!(validate_skill_subdir(Path::new("/"), &readme_path, None).is_err());

        // Invalid directory name fails.
        let bad_name_dir = dir.path.join("skills/BadName");
        fs::create_dir_all(&bad_name_dir).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(validate_skill_subdir(&bad_name_dir, &readme_path, None).is_err());

        // Valid name, missing SKILL.md fails.
        let skill_name = format!("symbiote-{slug}");
        let skill_dir = dir.path.join("skills").join(&skill_name);
        fs::create_dir_all(&skill_dir).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(validate_skill_subdir(&skill_dir, &readme_path, None).is_err());

        // Unreadable SKILL.md fails.
        dir.write(&format!("skills/{skill_name}/SKILL.md"), &[0xff, 0xfe])
            .map_err(TestCaseError::fail)?;
        prop_assert!(validate_skill_subdir(&skill_dir, &readme_path, None).is_err());

        // Invalid frontmatter fails.
        dir.write(&format!("skills/{skill_name}/SKILL.md"), b"no frontmatter\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(validate_skill_subdir(&skill_dir, &readme_path, None).is_err());

        // Mismatched name fails.
        dir.write(
            &format!("skills/{skill_name}/SKILL.md"),
            format!("---\nname: symbiote-{other_slug}\ndescription: Desc.\n---\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(validate_skill_subdir(&skill_dir, &readme_path, None).is_err());

        // Matching frontmatter fails if missing from README, passes if present or README absent.
        dir.write(
            &format!("skills/{skill_name}/SKILL.md"),
            format!("---\nname: {skill_name}\ndescription: Desc.\n---\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(validate_skill_subdir(&skill_dir, &readme_path, Some("# Empty\n")).is_err());
        let good_readme = format!("- {skill_name}/SKILL.md\n");
        prop_assert!(validate_skill_subdir(&skill_dir, &readme_path, Some(&good_readme)).is_ok());
        prop_assert!(validate_skill_subdir(&skill_dir, &readme_path, None).is_ok());
    }
}
