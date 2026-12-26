use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    CrateEntryFile, CrateTargetKind, collect_crate_entry_files, collect_in_tree_dep_paths,
    discover_package_dirs, discover_workspace_member_manifests, expand_in_tree_path_members,
    expand_member_glob_segments, glob_path_matches, glob_segment_matches, is_workspace_excluded,
    manifest_path_for_rel_dir, normalize_relative_path, read_child_workspace_dirs,
    target_crate_ident,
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
            let path = base.join(format!("symbiote-prop-ws-{label}-{pid}-{id}"));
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
    fn normalize_relative_path_collapses_dots_and_rejects_root_escape(
        a in "[a-z]{1,6}",
        b in "[a-z]{1,6}",
    ) {
        let mixed = format!("./{a}\\{b}/../{b}//.");
        prop_assert_eq!(normalize_relative_path(&mixed), Some(format!("{a}/{b}")));
        let escape = format!("{a}/../../{b}");
        prop_assert_eq!(normalize_relative_path(&escape), None);
        prop_assert_eq!(normalize_relative_path("."), Some(String::new()));
    }

    #[test]
    fn glob_segment_and_path_matchers_preserve_wildcard_semantics(
        prefix in "[a-z]{1,5}",
        mid in "[a-z]{1,5}",
        suffix in "[a-z]{1,5}",
    ) {
        let full = format!("{prefix}{mid}{suffix}");
        let star_pat = format!("{prefix}*{suffix}*");
        prop_assert!(glob_segment_matches(&star_pat, &full));
        prop_assert!(glob_segment_matches("*", &full));

        // Backtracking through `*` when suffix repeats.
        let repeat = format!("{prefix}ab{suffix}ab{suffix}");
        let bt_pat = format!("{prefix}*ab{suffix}");
        prop_assert!(glob_segment_matches(&bt_pat, &repeat));

        let q_pat = format!("?{}", &full[1..]);
        prop_assert!(glob_segment_matches(&q_pat, &full));
        let no_match = format!("{prefix}999");
        let bad_star = format!("{prefix}*{suffix}Z");
        prop_assert!(!glob_segment_matches(&no_match, &full));
        prop_assert!(!glob_segment_matches(&bad_star, &full));

        // Multi-segment `**` globs.
        prop_assert!(glob_path_matches("**", ""));
        let nested = format!("crates/{prefix}/{mid}/{suffix}");
        let deep_pat = format!("crates/**/{suffix}");
        prop_assert!(glob_path_matches(&deep_pat, &nested));
        prop_assert!(glob_path_matches("**/direct", "direct"));
        prop_assert!(!glob_path_matches("apps/*", &nested));

        // Exclusion matching (wildcard `*`, wildcard `?`, literal prefix, exact).
        let excludes = vec!["target/*".to_owned(), "tmp?".to_owned(), "vendor".to_owned()];
        prop_assert!(is_workspace_excluded("target/debug", &excludes));
        prop_assert!(is_workspace_excluded("tmp1", &excludes));
        prop_assert!(is_workspace_excluded("vendor", &excludes));
        prop_assert!(is_workspace_excluded("vendor/sub", &excludes));
        prop_assert!(!is_workspace_excluded("vendored", &excludes));
    }

    #[test]
    fn target_crate_ident_and_manifest_path_follow_cargo_conventions(
        a in "[a-z]{2,6}",
        b in "[a-z]{2,6}",
        idx in 0usize..10,
    ) {
        let pkg = format!("{a}-{b}");
        prop_assert_eq!(target_crate_ident(&pkg, idx, CrateTargetKind::Lib), format!("{a}_{b}"));
        prop_assert_eq!(
            target_crate_ident(&pkg, idx, CrateTargetKind::Bin),
            format!("{a}_{b}#bin{idx}")
        );

        let root = PathBuf::from("/repo");
        prop_assert_eq!(manifest_path_for_rel_dir(&root, ""), root.join("Cargo.toml"));
        prop_assert_eq!(
            manifest_path_for_rel_dir(&root, &pkg),
            root.join(&pkg).join("Cargo.toml")
        );
    }

    #[test]
    fn collect_in_tree_dep_paths_handles_direct_workspace_and_target_sections(
        dep_a in "da_[a-z]{2,6}",
        dep_b in "db_[a-z]{2,6}",
        dep_c in "dc_[a-z]{2,6}",
    ) {
        let ws_raw = format!(
            "{dep_b} = {{ path = \"crates/{dep_b}\" }}\n\
             esc = {{ path = \"../outside\" }}\n\
             reg = {{ version = \"1.0\" }}\n"
        );
        let ws_deps: toml::Table = toml::from_str(&ws_raw)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;

        let pkg_raw = format!(
            "[dependencies]\n\
             plain = \"1.0\"\n\
             {dep_a} = {{ path = \"../{dep_a}\" }}\n\
             {dep_b} = {{ workspace = true }}\n\
             esc = {{ workspace = true }}\n\
             reg = {{ workspace = true }}\n\
             escape = {{ path = \"../../../out\" }}\n\
             [target.'cfg(unix)'.dev-dependencies]\n\
             {dep_c} = {{ path = \"../{dep_c}\" }}\n\
             [target]\n\
             non_table = \"ignored\"\n"
        );
        let pkg_tbl: toml::Table = toml::from_str(&pkg_raw)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;

        let mut out = Vec::new();
        collect_in_tree_dep_paths(&pkg_tbl, "crates/root", Some(&ws_deps), &mut out);
        out.sort();
        let mut expected = vec![
            format!("crates/{dep_a}"),
            format!("crates/{dep_b}"),
            format!("crates/{dep_c}"),
        ];
        expected.sort();
        prop_assert_eq!(out, expected);

        // Root-level empty manifest_rel_dir also resolves direct path.
        let root_raw = format!("[build-dependencies]\n{dep_a} = {{ path = \"crates/{dep_a}\" }}\n");
        let root_tbl: toml::Table = toml::from_str(&root_raw)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let mut root_out = Vec::new();
        collect_in_tree_dep_paths(&root_tbl, "", None, &mut root_out);
        prop_assert_eq!(root_out, vec![format!("crates/{dep_a}")]);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn discover_workspace_members_handles_globs_excludes_and_in_tree_path_deps(
        crate_a in "c[a-z]{2,6}",
        crate_b in "d[a-z]{2,6}",
        crate_t in "t[a-z]{2,6}",
    ) {
        let dir = PropTempDir::new("members").map_err(TestCaseError::fail)?;

        // Missing [workspace], missing members, invalid member entry.
        let empty_tbl = toml::Table::new();
        prop_assert!(discover_workspace_member_manifests(&dir.path, &empty_tbl).is_err());

        let no_members: toml::Table = toml::from_str("[workspace]\n")
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(discover_workspace_member_manifests(&dir.path, &no_members).is_err());

        let bad_member: toml::Table = toml::from_str("[workspace]\nmembers = [\"\"]\n")
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(discover_workspace_member_manifests(&dir.path, &bad_member).is_err());

        let escape_member: toml::Table = toml::from_str("[workspace]\nmembers = [\"../escape\"]\n")
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(discover_workspace_member_manifests(&dir.path, &escape_member).is_err());

        let missing_manifest: toml::Table =
            toml::from_str("[workspace]\nmembers = [\"crates/missing\"]\n")
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(discover_workspace_member_manifests(&dir.path, &missing_manifest).is_err());

        // Populate a realistic tree:
        // - crates/{crate_a}: matched by glob, depends on transitive crates/{crate_t},
        //   nested workspace crates/nested, excluded crates/excl, root "..", and missing dep
        // - crates/{crate_b}: explicit member
        // - crates/no-manifest: dir without Cargo.toml
        // - crates/target, crates/.git, crates/file.txt: skipped by read_child_workspace_dirs
        // - deep/sub/leaf: matched by `**` glob
        dir.write(
            &format!("crates/{crate_a}/Cargo.toml"),
            format!(
                "[package]\nname = \"{crate_a}\"\n\
                 [dependencies]\n\
                 {crate_t} = {{ path = \"../../extra/{crate_t}\" }}\n\
                 nested = {{ path = \"../../extra/nested\" }}\n\
                 excl = {{ path = \"../excl\" }}\n\
                 root = {{ path = \"../..\" }}\n\
                 ghost = {{ path = \"../../extra/ghost\" }}\n"
            )
            .as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        dir.write(
            &format!("extra/{crate_t}/Cargo.toml"),
            format!("[package]\nname = \"{crate_t}\"\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        dir.write("extra/nested/Cargo.toml", b"[workspace]\nmembers = []\n")
            .map_err(TestCaseError::fail)?;
        dir.write("crates/excl/Cargo.toml", b"[package]\nname = \"excl\"\n")
            .map_err(TestCaseError::fail)?;
        dir.write(
            &format!("crates/{crate_b}/Cargo.toml"),
            format!("[package]\nname = \"{crate_b}\"\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        dir.write("crates/no-manifest/README.md", b"no cargo\n").map_err(TestCaseError::fail)?;
        dir.write("crates/file.txt", b"ignored\n").map_err(TestCaseError::fail)?;
        dir.write("crates/.git/HEAD", b"ref: refs/heads/main\n").map_err(TestCaseError::fail)?;
        dir.write("crates/target/out.txt", b"ignored\n").map_err(TestCaseError::fail)?;
        dir.write("deep/sub/leaf/Cargo.toml", b"[package]\nname = \"leaf\"\n")
            .map_err(TestCaseError::fail)?;
        dir.write("topglob/Cargo.toml", b"[package]\nname = \"topglob\"\n")
            .map_err(TestCaseError::fail)?;
        // Also seed an invalid TOML member and unreadable member via expand_in_tree_path_members.
        dir.write("crates/badtoml/Cargo.toml", b"not valid toml ===\n")
            .map_err(TestCaseError::fail)?;

        let root_toml = format!(
            "[workspace]\n\
             members = [\"crates//*\", \"crates/{crate_b}\", \"crates/excl\", \"deep/**/leaf\", \"./topglo?\", \"nonexistent/*\"]\n\
             exclude = [\"crates/excl\", \"crates/badtoml\", \"\", 123]\n"
        );
        let root_tbl: toml::Table =
            toml::from_str(&root_toml).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let discovered = discover_workspace_member_manifests(&dir.path, &root_tbl)
            .map_err(TestCaseError::fail)?;
        let expected: BTreeSet<PathBuf> = [
            dir.path.join(format!("crates/{crate_a}/Cargo.toml")),
            dir.path.join(format!("crates/{crate_b}/Cargo.toml")),
            dir.path.join(format!("extra/{crate_t}/Cargo.toml")),
            dir.path.join("deep/sub/leaf/Cargo.toml"),
            dir.path.join("topglob/Cargo.toml"),
        ]
        .into_iter()
        .collect();
        let actual: BTreeSet<PathBuf> = discovered.into_iter().collect();
        prop_assert_eq!(actual, expected);

        // Directly exercise expand_in_tree_path_members skip paths (missing manifest & invalid TOML).
        let mut seed_dirs: BTreeSet<String> =
            ["crates/missing-seed".to_owned(), "crates/badtoml".to_owned()].into_iter().collect();
        expand_in_tree_path_members(&dir.path, None, &[], &mut seed_dirs);
        prop_assert_eq!(seed_dirs.len(), 2);

        // Exercise `**` at root (empty cur_rel) and unreadable dir error propagation.
        let mut starstar_out = BTreeSet::new();
        let ss_res = expand_member_glob_segments(&dir.path, "", &["**", "leaf"], &mut starstar_out);
        prop_assert!(ss_res.is_ok());
        prop_assert!(starstar_out.contains("deep/sub/leaf"));

        let child_dirs = read_child_workspace_dirs(&dir.path.join("crates"))
            .map_err(TestCaseError::fail)?;
        prop_assert!(!child_dirs.contains(&".git".to_owned()));
        prop_assert!(!child_dirs.contains(&"target".to_owned()));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let locked = dir.path.join("locked");
            fs::create_dir_all(&locked).map_err(|e| TestCaseError::fail(e.to_string()))?;
            let orig = fs::metadata(&locked)
                .map_err(|e| TestCaseError::fail(e.to_string()))?
                .permissions();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;

            let r1 = read_child_workspace_dirs(&locked);
            let mut tmp_out = BTreeSet::new();
            let r2 = expand_member_glob_segments(&dir.path, "locked", &["*"], &mut tmp_out);
            let r3 = expand_member_glob_segments(&dir.path, "locked", &["**"], &mut tmp_out);
            let r4 = expand_member_glob_segments(&dir.path, "", &["**", "locked", "*"], &mut tmp_out);
            let r5 = expand_member_glob_segments(&dir.path, "", &["**", "any"], &mut tmp_out);
            let r6 = expand_member_glob_segments(&dir.path, "", &["lock*", "*"], &mut tmp_out);
            let locked_tbl: toml::Table = toml::from_str("[workspace]\nmembers = [\"locked/*\"]\n")
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let r7 = discover_workspace_member_manifests(&dir.path, &locked_tbl);

            fs::set_permissions(&locked, orig).map_err(|e| TestCaseError::fail(e.to_string()))?;
            prop_assert!(r1.is_err());
            prop_assert!(r2.is_err());
            prop_assert!(r3.is_err());
            prop_assert!(r4.is_err());
            prop_assert!(r5.is_err());
            prop_assert!(r6.is_err());
            prop_assert!(r7.is_err());
        }
    }

    #[test]
    fn discover_package_dirs_and_collect_crate_entry_files_cover_manifest_variants(
        pkg_name in "p[a-z]{2,6}",
        bin_name in "b[a-z]{2,6}",
    ) {
        let dir = PropTempDir::new("pkgs").map_err(TestCaseError::fail)?;

        // Missing root_dir returns empty Vec.
        let missing = discover_package_dirs(&dir.path.join("absent"))
            .map_err(TestCaseError::fail)?;
        prop_assert!(missing.is_empty());

        // Populate root with file, dir without Cargo.toml, and two packages (testing sort).
        dir.write("crates/stray.txt", b"ignored\n").map_err(TestCaseError::fail)?;
        dir.write("crates/empty_dir/readme.md", b"no cargo\n").map_err(TestCaseError::fail)?;
        dir.write(
            &format!("crates/{pkg_name}/Cargo.toml"),
            format!("[package]\nname = \"{pkg_name}\"\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        dir.write(
            "crates/aa_dup/Cargo.toml",
            format!("[package]\nname = \"{pkg_name}\"\n").as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        let found = discover_package_dirs(&dir.path.join("crates"))
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(found.len(), 2);

        // Error cases for discover_package_dirs: missing name, invalid TOML, unreadable Cargo.toml.
        dir.write("crates/noname/Cargo.toml", b"[package]\nversion = \"0.1.0\"\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(discover_package_dirs(&dir.path.join("crates")).is_err());
        dir.write("crates/noname/Cargo.toml", b"invalid = [toml\n")
            .map_err(TestCaseError::fail)?;
        prop_assert!(discover_package_dirs(&dir.path.join("crates")).is_err());
        dir.write("crates/noname/Cargo.toml", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        prop_assert!(discover_package_dirs(&dir.path.join("crates")).is_err());

        // collect_crate_entry_files without Cargo.toml (autolib + autobins + src/bin/*.rs + dir/main.rs).
        let no_toml = dir.path.join("no_toml");
        dir.write("no_toml/src/lib.rs", b"").map_err(TestCaseError::fail)?;
        dir.write("no_toml/src/main.rs", b"").map_err(TestCaseError::fail)?;
        dir.write(&format!("no_toml/src/bin/{bin_name}.rs"), b"").map_err(TestCaseError::fail)?;
        dir.write("no_toml/src/bin/ignored.txt", b"").map_err(TestCaseError::fail)?;
        dir.write("no_toml/src/bin/subdir/main.rs", b"").map_err(TestCaseError::fail)?;
        let entries: Vec<CrateEntryFile> =
            collect_crate_entry_files(&no_toml).map_err(TestCaseError::fail)?;
        prop_assert_eq!(entries.len(), 4);

        // Explicit [lib] with custom path, explicit [[bin]] variants, autolib/autobins = false, dedup.
        let custom = dir.path.join("custom");
        dir.write("custom/src/custom_lib.rs", b"").map_err(TestCaseError::fail)?;
        dir.write("custom/src/custom_bin.rs", b"").map_err(TestCaseError::fail)?;
        dir.write("custom/src/main.rs", b"").map_err(TestCaseError::fail)?;
        dir.write(&format!("custom/src/bin/{bin_name}.rs"), b"").map_err(TestCaseError::fail)?;
        dir.write("custom/src/bin/sub/main.rs", b"").map_err(TestCaseError::fail)?;
        dir.write(
            "custom/Cargo.toml",
            format!(
                "bin = [\n\
                   \"ignored-non-table\",\n\
                   {{ path = \"src/custom_bin.rs\" }},\n\
                   {{ path = \"src/custom_bin.rs\" }},\n\
                   {{ name = \"{bin_name}\" }},\n\
                   {{ name = \"sub\" }},\n\
                   {{ name = \"{pkg_name}\" }},\n\
                   {{ name = \"other\" }},\n\
                   {{ other_field = true }},\n\
                 ]\n\
                 [package]\nname = \"{pkg_name}\"\nautolib = false\nautobins = false\n\
                 [lib]\npath = \"src/custom_lib.rs\"\n"
            )
            .as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        let custom_entries = collect_crate_entry_files(&custom).map_err(TestCaseError::fail)?;
        prop_assert_eq!(custom_entries.len(), 5);

        // Explicit [lib] without `path` falls back to `src/lib.rs`, and unnamed package bin matches `src/main.rs`.
        let fallback_lib = dir.path.join("fallback_lib");
        dir.write("fallback_lib/src/lib.rs", b"").map_err(TestCaseError::fail)?;
        dir.write("fallback_lib/src/main.rs", b"").map_err(TestCaseError::fail)?;
        dir.write(
            "fallback_lib/Cargo.toml",
            b"[lib]\nname = \"fallback\"\n[[bin]]\nname = \"any\"\n",
        )
        .map_err(TestCaseError::fail)?;
        let fb_entries = collect_crate_entry_files(&fallback_lib).map_err(TestCaseError::fail)?;
        prop_assert_eq!(fb_entries.len(), 2);

        // autolib = false without explicit [lib] omits src/lib.rs.
        let no_autolib = dir.path.join("no_autolib");
        dir.write("no_autolib/src/lib.rs", b"").map_err(TestCaseError::fail)?;
        dir.write("no_autolib/Cargo.toml", b"[package]\nname = \"nolib\"\nautolib = false\nautobins = false\n")
            .map_err(TestCaseError::fail)?;
        let nolib_entries = collect_crate_entry_files(&no_autolib).map_err(TestCaseError::fail)?;
        prop_assert!(nolib_entries.is_empty());

        // Invalid TOML and invalid UTF-8 Cargo.toml fail closed.
        dir.write("fallback_lib/Cargo.toml", b"bad = [toml\n").map_err(TestCaseError::fail)?;
        prop_assert!(collect_crate_entry_files(&fallback_lib).is_err());
        dir.write("fallback_lib/Cargo.toml", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        prop_assert!(collect_crate_entry_files(&fallback_lib).is_err());

        // Unreadable root_dir and unreadable src/bin fail closed.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let locked_root = dir.path.join("locked_root");
            fs::create_dir_all(&locked_root).map_err(|e| TestCaseError::fail(e.to_string()))?;
            let orig_r = fs::metadata(&locked_root)
                .map_err(|e| TestCaseError::fail(e.to_string()))?
                .permissions();
            fs::set_permissions(&locked_root, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let r_pkg = discover_package_dirs(&locked_root);
            fs::set_permissions(&locked_root, orig_r)
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            prop_assert!(r_pkg.is_err());

            let locked_bin = no_toml.join("src/bin");
            let orig_b = fs::metadata(&locked_bin)
                .map_err(|e| TestCaseError::fail(e.to_string()))?
                .permissions();
            fs::set_permissions(&locked_bin, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let r_bin = collect_crate_entry_files(&no_toml);
            fs::set_permissions(&locked_bin, orig_b)
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            prop_assert!(r_bin.is_err());
        }
    }
}
