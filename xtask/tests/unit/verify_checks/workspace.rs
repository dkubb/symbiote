use super::*;

#[test]
fn workspace_member_discovery_covers_explicit_tools_member_and_path_deps() -> Result<(), String> {
    const REV: &str = "125026ed390ff25d6d20344377719a699ed61cb8";
    let dir = TempDir::new("workspace-member-discovery")?;
    dir.write(
            "Cargo.toml",
            &format!(
                "[workspace]\nmembers = [\"crates/*\", \"tools/example\"]\nexclude = [\"xtask\", \"tools/excluded\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
        )?;
    dir.write(
            "xtask/Cargo.toml",
            &format!(
                "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
        )?;
    dir.write(
        "docs/verification.md",
        &format!("# Verification\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
    )?;
    dir.write(
        "docs/verin-feature-requests.md",
        &format!("# Requests\n\n- `https://github.com/dkubb/verin.git` rev `{REV}`\n"),
    )?;
    dir.write("Cargo.lock", &sample_verin_lockfile(REV))?;
    dir.write("xtask/Cargo.lock", &sample_verin_lockfile(REV))?;
    dir.write(
            "crates/symbiote-petri/Cargo.toml",
            "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = { workspace = true }\n",
        )?;
    // Excluded crate with bad verin pin must be ignored because `[workspace].exclude` skips it.
    dir.write(
            "tools/excluded/Cargo.toml",
            "[package]\nname = \"excluded-tool\"\n[dependencies]\nverin = { path = \"../local-verin\" }\n",
        )?;

    // Explicit member `tools/example` missing `verin/verus` forwarding must fail forwarding check.
    dir.write(
            "tools/example/Cargo.toml",
            "[package]\nname = \"symbiote-example\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = []\n[dependencies]\nverin = { workspace = true }\n",
        )?;
    let fwd_err = check_verus_feature_forwarding(&dir.path)
        .err()
        .ok_or_else(|| "expected tools/example to fail verus forwarding".to_owned())?;
    assert!(fwd_err.contains("symbiote-example"), "unexpected error: {fwd_err}");

    // Explicit member `tools/example` with inline verin pin must fail pin parity check.
    dir.write(
            "tools/example/Cargo.toml",
            &format!(
                "[package]\nname = \"symbiote-example\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\n"
            ),
        )?;
    assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));
    let pin_err = super::check_verin_pin_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected tools/example to fail verin pin parity".to_owned())?;
    assert!(pin_err.contains("tools/example"), "unexpected error: {pin_err}");

    // Implicit in-tree non-excluded path dependency from `tools/example` is also discovered,
    // while an escaping `[workspace.dependencies]` path is ignored without failing.
    dir.write(
            "Cargo.toml",
            &format!(
                "[workspace]\nmembers = [\"crates/*\", \"tools/example\"]\nexclude = [\"xtask\", \"tools/excluded\"]\n\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{REV}\", default-features = false }}\nescaping-dep = {{ path = \"../outside-workspace\" }}\n"
            ),
        )?;
    dir.write(
            "tools/example/Cargo.toml",
            "[package]\nname = \"symbiote-example\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\", \"symbiote-implicit/verus\"]\n[dependencies]\nverin = { workspace = true }\nescaping-dep = { workspace = true }\nsymbiote-implicit = { path = \"../implicit-helper\" }\n",
        )?;
    dir.write(
            "tools/implicit-helper/Cargo.toml",
            "[package]\nname = \"symbiote-implicit\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = []\n[dependencies]\nverin = { path = \"../local-verin\" }\n",
        )?;
    let implicit_fwd_err = check_verus_feature_forwarding(&dir.path)
        .err()
        .ok_or_else(|| "expected implicit path dep to fail verus forwarding".to_owned())?;
    assert!(implicit_fwd_err.contains("symbiote-implicit"), "unexpected error: {implicit_fwd_err}");
    let implicit_pin_err = super::check_verin_pin_parity(&dir.path)
        .err()
        .ok_or_else(|| "expected implicit path dep to fail verin pin parity".to_owned())?;
    assert!(implicit_pin_err.contains("implicit-helper"), "unexpected error: {implicit_pin_err}");

    dir.write(
            "tools/implicit-helper/Cargo.toml",
            "[package]\nname = \"symbiote-implicit\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = { workspace = true }\n",
        )?;
    assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));
    assert_eq!(super::check_verin_pin_parity(&dir.path), Ok(()));
    Ok(())
}

#[test]
fn workspace_helpers_cover_globs_excludes_package_dirs_and_entry_files() -> Result<(), String> {
    use super::super::workspace::{
        CrateTargetKind, collect_crate_entry_files, discover_workspace_member_manifests,
        target_crate_ident,
    };

    assert_eq!(target_crate_ident("demo-pkg", 0, CrateTargetKind::Lib), "demo_pkg");
    assert_eq!(target_crate_ident("demo-pkg", 2, CrateTargetKind::Bin), "demo_pkg#bin2");

    // Root Cargo.toml validation errors: missing [workspace], missing members, bad member entry,
    // escaping relative path.
    let root_err_dir = TempDir::new("ws-root-errors")?;
    for bad_root in [
        "[package]\nname = \"solo\"\n",
        "[workspace]\n",
        "[workspace]\nmembers = [123]\n",
        "[workspace]\nmembers = [\"\"]\n",
        "[workspace]\nmembers = [\"../escape\"]\n",
    ] {
        let tbl: toml::Table = toml::from_str(bad_root).map_err(|err| err.to_string())?;
        assert!(
            discover_workspace_member_manifests(&root_err_dir.path, &tbl).is_err(),
            "expected error for `{bad_root}`"
        );
    }

    // Complex workspace: root `.` member, `**` recursive glob, `?` and `*` globs,
    // trailing `*`, glob and prefix excludes, ignored `.git`/`target` dirs, non-dir files,
    // multi-segment literal member, nested `[workspace]` dep, missing dep, excluded dep,
    // invalid/unreadable member dep, workspace dep with/without path, target dep non-table.
    let ws = TempDir::new("ws-globs")?;
    ws.write("README.md", "top-level non-dir\n")?;
    ws.write("target/ignored/Cargo.toml", "[package]\nname = \"ignored\"\n")?;
    ws.write("crates/.git/Cargo.toml", "[package]\nname = \"git-ignored\"\n")?;
    ws.write("crates/README.md", "non-dir inside crates\n")?;
    ws.write("crates/no-manifest/lib.rs", "// no Cargo.toml\n")?;
    ws.write("crates/a1/Cargo.toml", "[package]\nname = \"a1\"\n")?;
    ws.write("crates/ab2/Cargo.toml", "[package]\nname = \"ab2\"\n")?;
    ws.write("crates/deep/nested/pkg/Cargo.toml", "[package]\nname = \"deep-pkg\"\n")?;
    ws.write("crates/deep/excluded-glob/Cargo.toml", "[package]\nname = \"ex-glob\"\n")?;
    ws.write("crates/deep/excluded-prefix/sub/Cargo.toml", "[package]\nname = \"ex-pref\"\n")?;
    ws.write("tools/sub/explicit/Cargo.toml", "[package]\nname = \"explicit\"\n")?;
    ws.write("tools/ex-explicit/Cargo.toml", "[package]\nname = \"ex-explicit\"\n")?;
    ws.write("deps/ws-path/Cargo.toml", "[package]\nname = \"ws-path\"\n")?;
    ws.write(
        "deps/nested-ws/Cargo.toml",
        "[workspace]\nmembers = []\n[package]\nname = \"nested-ws\"\n",
    )?;
    ws.write("deps/bad-toml/Cargo.toml", "invalid = = =\n")?;
    ws.write(
        "Cargo.toml",
        concat!(
            "[package]\nname = \"root-pkg\"\n",
            "[dependencies]\n",
            "ws-path = { workspace = true }\n",
            "ws-no-path = { workspace = true }\n",
            "plain-ver = \"1.0\"\n",
            "table-ver = { version = \"1.0\" }\n",
            "nested-ws = { path = \"deps/nested-ws\" }\n",
            "missing-dep = { path = \"deps/does-not-exist\" }\n",
            "excluded-dep = { path = \"crates/deep/excluded-prefix/sub\" }\n",
            "bad-toml = { path = \"deps/bad-toml\" }\n",
            "[target]\n",
            "not-a-table = 1\n",
            "[workspace]\n",
            "members = [\".\", \"./crates//a?\", \"crates/a*2*\", \"crates/deep/**\", \"tools/sub/explicit\", \"tools/ex-explicit\", \"*missing*\"]\n",
            "exclude = [\"**/excluded-glob\", \"crates/**/excluded-prefix\", \"crates/deep/excluded-prefix\", \"tools/ex-explicit\", \"crates/*nonmatch\"]\n",
            "[workspace.dependencies]\n",
            "ws-path = { path = \"deps/ws-path\" }\n",
            "ws-no-path = \"1.0\"\n",
        ),
    )?;
    let root_raw = fs::read_to_string(ws.path.join("Cargo.toml")).map_err(|e| e.to_string())?;
    let root_tbl: toml::Table = toml::from_str(&root_raw).map_err(|e| e.to_string())?;
    let manifests = discover_workspace_member_manifests(&ws.path, &root_tbl)?;
    let rels: Vec<String> = manifests
        .iter()
        .map(|p| p.strip_prefix(&ws.path).unwrap_or(p).to_string_lossy().replace('\\', "/"))
        .collect();
    assert!(rels.contains(&"Cargo.toml".to_owned()), "missing root Cargo.toml: {rels:?}");
    assert!(rels.contains(&"crates/a1/Cargo.toml".to_owned()), "missing a1: {rels:?}");
    assert!(rels.contains(&"crates/ab2/Cargo.toml".to_owned()), "missing ab2: {rels:?}");
    assert!(
        rels.contains(&"crates/deep/nested/pkg/Cargo.toml".to_owned()),
        "missing deep-pkg: {rels:?}"
    );
    assert!(rels.contains(&"deps/ws-path/Cargo.toml".to_owned()), "missing ws-path: {rels:?}");
    assert!(!rels.iter().any(|r| r.contains("excluded")), "excluded leaked: {rels:?}");
    assert!(!rels.iter().any(|r| r.contains("nested-ws")), "nested-ws leaked: {rels:?}");

    // Also cover `**` at root level (`**/pkg`), `?` exclude, multi-segment `**` match,
    // top-level `*` glob (`cur_rel.is_empty()`), dep without `[workspace].dependencies` match,
    // and empty/root dep path (`path = "."`).
    let root_glob_tbl: toml::Table = toml::from_str(
        "[workspace]\nmembers = [\"**/pkg\", \"crates/a*b*2\", \"crat*\", \"tool*\"]\nexclude = [\"crates/deep/excluded-glo?\", \"**/excluded*\"]\n",
    )
    .map_err(|e| e.to_string())?;
    let root_glob_res = discover_workspace_member_manifests(&ws.path, &root_glob_tbl)?;
    assert!(root_glob_res.len() >= 2);

    // Dep with `path = "."` from root hits `dep_dir.is_empty()` skip in expand_in_tree_path_members,
    // and workspace dep pointing to a key not in `[workspace.dependencies]` hits None branch.
    ws.write(
        "Cargo.toml",
        concat!(
            "[package]\nname = \"root-pkg\"\n",
            "[dependencies]\n",
            "self-dep = { path = \".\" }\n",
            "missing-ws-dep = { workspace = true }\n",
            "[workspace]\nmembers = [\".\"]\n",
        ),
    )?;
    let self_tbl: toml::Table =
        toml::from_str(&fs::read_to_string(ws.path.join("Cargo.toml")).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    assert_eq!(discover_workspace_member_manifests(&ws.path, &self_tbl)?.len(), 1);

    // `[[bin]]` with `name` when `[package]` has no `name` hits `pkg_name.is_none()` branch.
    let no_pkg_name_bin = TempDir::new("ws-bin-no-pkg-name")?;
    no_pkg_name_bin.write("Cargo.toml", "[[bin]]\nname = \"solo\"\n")?;
    no_pkg_name_bin.write("src/main.rs", "fn main() {}\n")?;
    assert_eq!(collect_crate_entry_files(&no_pkg_name_bin.path)?.len(), 1);

    Ok(())
}

#[cfg(unix)]
#[test]
fn workspace_member_discovery_fails_closed_on_unreadable_glob_subdirs() -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;

    use super::super::workspace::discover_workspace_member_manifests;

    // Unreadable nested subdir during `**` expansion hits error propagation in `**` branch.
    {
        let locked_deep = TempDir::new("ws-locked-deep")?;
        let ddir = locked_deep.path.join("crates/locked");
        fs::create_dir_all(&ddir).map_err(|e| e.to_string())?;
        fs::set_permissions(&ddir, fs::Permissions::from_mode(0o000)).map_err(|e| e.to_string())?;
        let tbl: toml::Table = toml::from_str("[workspace]\nmembers = [\"crates/**\"]\n")
            .map_err(|e| e.to_string())?;
        let deep_res = discover_workspace_member_manifests(&locked_deep.path, &tbl);
        fs::set_permissions(&ddir, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        assert!(deep_res.is_err());

        // `**/*` where inner `*` fails hits line 123 error propagation, and `*/*` where inner fails hits line 134.
        let tbl2: toml::Table = toml::from_str("[workspace]\nmembers = [\"crates/*/sub/*\"]\n")
            .map_err(|e| e.to_string())?;
        let sub_lock = locked_deep.path.join("crates/a/sub");
        fs::create_dir_all(&sub_lock).map_err(|e| e.to_string())?;
        fs::set_permissions(&sub_lock, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let res2 = discover_workspace_member_manifests(&locked_deep.path, &tbl2);
        fs::set_permissions(&sub_lock, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        assert!(res2.is_err());

        // `**/*` where rest fails immediately on cur_dir (cur_dir is locked).
        let locked_root_sub = TempDir::new("ws-locked-starstar")?;
        let sdir = locked_root_sub.path.join("crates");
        fs::create_dir_all(&sdir).map_err(|e| e.to_string())?;
        fs::set_permissions(&sdir, fs::Permissions::from_mode(0o000)).map_err(|e| e.to_string())?;
        let tbl3: toml::Table = toml::from_str("[workspace]\nmembers = [\"crates/**/*\"]\n")
            .map_err(|e| e.to_string())?;
        let res3 = discover_workspace_member_manifests(&locked_root_sub.path, &tbl3);
        fs::set_permissions(&sdir, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        assert!(res3.is_err());
    }

    Ok(())
}

#[test]
fn workspace_package_dirs_and_crate_entry_files_cover_errors_and_bins() -> Result<(), String> {
    use super::super::workspace::{
        CrateEntryFile, CrateTargetKind, collect_crate_entry_files, discover_package_dirs,
        discover_workspace_member_manifests,
    };

    // discover_package_dirs: non-dir, dir without Cargo.toml, duplicate package name tie-break,
    // invalid UTF-8, invalid TOML, missing [package] name.
    let pkg_dir = TempDir::new("ws-pkg-dirs")?;
    pkg_dir.write("crates/README.md", "not a dir")?;
    pkg_dir.write("crates/empty/file.txt", "no Cargo.toml")?;
    pkg_dir.write("crates/dup-b/Cargo.toml", "[package]\nname = \"same\"\n")?;
    pkg_dir.write("crates/dup-a/Cargo.toml", "[package]\nname = \"same\"\n")?;
    let found = discover_package_dirs(&pkg_dir.path.join("crates"))?;
    assert_eq!(found.len(), 2);
    assert!(found[0].1.ends_with("dup-a"));
    assert!(found[1].1.ends_with("dup-b"));

    pkg_dir.write("crates/bad/Cargo.toml", "[package]\n")?;
    assert!(discover_package_dirs(&pkg_dir.path.join("crates")).is_err());
    pkg_dir.write("crates/bad/Cargo.toml", "bad = = =")?;
    assert!(discover_package_dirs(&pkg_dir.path.join("crates")).is_err());
    pkg_dir.write_bytes("crates/bad/Cargo.toml", &[0xff])?;
    assert!(discover_package_dirs(&pkg_dir.path.join("crates")).is_err());

    // collect_crate_entry_files: missing Cargo.toml, invalid UTF-8, invalid TOML,
    // explicit [[bin]] (non-table, name matching pkg_name, empty table, duplicate path),
    // src/bin/*.rs, src/bin/*/main.rs, and non-.rs file in src/bin.
    let no_manifest = TempDir::new("ws-no-manifest")?;
    no_manifest.write("src/lib.rs", "")?;
    let entries = collect_crate_entry_files(&no_manifest.path)?;
    assert_eq!(
        entries,
        vec![CrateEntryFile {
            kind: CrateTargetKind::Lib,
            path: no_manifest.path.join("src/lib.rs")
        }]
    );

    let bin_pkg = TempDir::new("ws-bins")?;
    bin_pkg.write("src/lib.rs", "")?;
    bin_pkg.write("src/main.rs", "fn main() {}\n")?;
    bin_pkg.write("src/bin/tool.rs", "fn main() {}\n")?;
    bin_pkg.write("src/bin/sub/main.rs", "fn main() {}\n")?;
    bin_pkg.write("src/bin/README.md", "ignored\n")?;
    bin_pkg.write(
        "Cargo.toml",
        concat!(
            "[package]\nname = \"demo\"\n",
            "[[bin]]\nname = \"demo\"\n",
            "[[bin]]\npath = \"src/main.rs\"\n",
            "[[bin]]\ntest = false\n",
        ),
    )?;
    let bin_entries = collect_crate_entry_files(&bin_pkg.path)?;
    assert_eq!(bin_entries.len(), 4);

    // Non-table entry inside top-level `bin = ["bad"]` is skipped cleanly.
    bin_pkg.write("Cargo.toml", "bin = [\"bad\"]\n[package]\nname = \"demo\"\n")?;
    assert_ne!(collect_crate_entry_files(&bin_pkg.path)?.len(), 0);

    // Invalid TOML and invalid UTF-8 fail closed.
    bin_pkg.write("Cargo.toml", "bad = = =")?;
    assert!(collect_crate_entry_files(&bin_pkg.path).is_err());
    bin_pkg.write_bytes("Cargo.toml", &[0xff])?;
    assert!(collect_crate_entry_files(&bin_pkg.path).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        // Unreadable src/bin dir fails closed in collect_crate_entry_files.
        let locked_bin = TempDir::new("ws-locked-bin")?;
        locked_bin.write("Cargo.toml", "[package]\nname = \"demo\"\n")?;
        let bdir = locked_bin.path.join("src/bin");
        fs::create_dir_all(&bdir).map_err(|e| e.to_string())?;
        fs::set_permissions(&bdir, fs::Permissions::from_mode(0o000)).map_err(|e| e.to_string())?;
        let bin_res = collect_crate_entry_files(&locked_bin.path);
        fs::set_permissions(&bdir, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        assert!(bin_res.is_err());

        // Unreadable dir during glob expansion fails closed.
        let locked_glob = TempDir::new("ws-locked-glob")?;
        let gdir = locked_glob.path.join("crates");
        fs::create_dir_all(&gdir).map_err(|e| e.to_string())?;
        fs::set_permissions(&gdir, fs::Permissions::from_mode(0o000)).map_err(|e| e.to_string())?;
        let tbl: toml::Table =
            toml::from_str("[workspace]\nmembers = [\"crates/*\"]\n").map_err(|e| e.to_string())?;
        let glob_res = discover_workspace_member_manifests(&locked_glob.path, &tbl);
        fs::set_permissions(&gdir, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        assert!(glob_res.is_err());
    }

    Ok(())
}
