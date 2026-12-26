use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    HygieneScanFlags, REQUIRED_TCB_ZERO_ESCAPE_MARKERS, check_no_python, check_rust_hygiene,
    check_tcb_manifest, check_tier0_isolation, collect_files, contains_identifier_word,
    discover_all_verus_package_names, file_has_forbid_unsafe_code, file_has_python_shebang,
    find_crate_manifest_dir, find_forbidden_tier0_manifest_dep, find_rust_hygiene_violations,
    has_python_shebang, is_crate_root_source, is_markdown_table_separator, is_python_extension,
    parse_workspace_dependencies, path_targets_symbiote_crate, scan_rust_file_hygiene,
    word_matches_stem,
};

static HYGIENE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct HygieneTempDir {
    path: PathBuf,
}

impl HygieneTempDir {
    fn new(label: &str) -> Result<Self, String> {
        let id = HYGIENE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-xtask-hygiene-{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).map_err(|e| e.to_string())?;
        Ok(Self { path })
    }

    fn write(&self, rel: &str, content: &str) -> Result<PathBuf, String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(&target, content).map_err(|e| e.to_string())?;
        Ok(target)
    }
}

impl Drop for HygieneTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn valid_tcb_header() -> String {
    let markers = REQUIRED_TCB_ZERO_ESCAPE_MARKERS.join(", ");
    format!("# Verification\n\nPolicy: {markers}\n\n## 2. Verus Proof Surface by Crate\n\n")
}

#[test]
fn shebang_tokenizer_and_python_extension_cover_all_escape_option_and_uv_branches() {
    for ext in ["a.py", "a.pyw", "a.pyi", "a.pyz"] {
        assert!(is_python_extension(Path::new(ext)), "expected python ext for {ext}");
    }
    assert!(!is_python_extension(Path::new("a.rs")));

    // Double-quoted non-underscore escape (`\t`), leading `\_` outside token, `#` comments vs
    // embedded `#`, and trailing whitespace (`in_token == false` at EOL).
    assert!(has_python_shebang(b"#!/usr/bin/env -S \"py\\thon3\"\n"));
    assert!(has_python_shebang(b"#!/usr/bin/env -S \\_python3   \n"));
    assert!(has_python_shebang(b"#!/usr/bin/env python3 # trailing comment\n"));
    assert!(!has_python_shebang(b"#!/usr/bin/env foo#bar\n"));

    // `env` option parsing: `--`, `-S-u`, `-S--`, `-SFOO=1`, empty quoted token `""`, and no command.
    assert!(has_python_shebang(b"#!/usr/bin/env -- python3\n"));
    assert!(has_python_shebang(b"#!/usr/bin/env -S-u FOO python3\n"));
    assert!(has_python_shebang(b"#!/usr/bin/env -S-- python3\n"));
    assert!(has_python_shebang(b"#!/usr/bin/env -S-i python3\n"));
    assert!(has_python_shebang(b"#!/usr/bin/env -SFOO=1 python3\n"));
    assert!(has_python_shebang(b"#!/usr/bin/env \"\" python3\n"));
    assert!(!has_python_shebang(b"#!/usr/bin/env -i FOO=1\n"));
    assert!(!has_python_shebang(b"#!   \n"));

    // `uv run` with `--script=<path>` and short value flag `-p` stopping `-s` scan.
    assert!(has_python_shebang(b"#!/usr/bin/env -S uv run --script=demo\n"));
    assert!(!has_python_shebang(b"#!/usr/bin/env -S uv run -ps 3.12 tool\n"));
}

#[test]
fn collect_files_skips_ignored_dirs_and_propagates_unreadable_dir_and_file_errors()
-> Result<(), String> {
    let dir = HygieneTempDir::new("collect")?;
    dir.write(".git/config", "ignored")?;
    dir.write("target/debug/out", "ignored")?;
    dir.write(".tools/bin", "ignored")?;
    dir.write("mutants.out/log", "ignored")?;
    dir.write("src/ok.txt", "hello")?;

    let mut files = Vec::new();
    collect_files(&dir.path, &mut files)?;
    assert_eq!(files, vec![dir.path.join("src/ok.txt")]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let blocked = dir.path.join("blocked");
        fs::create_dir_all(&blocked).map_err(|e| e.to_string())?;
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        let dir_err = collect_files(&dir.path, &mut out);
        let no_py_dir_err = check_no_python(&dir.path);
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        assert!(dir_err.as_ref().is_err_and(|m| m.contains("failed to read directory")));
        assert!(no_py_dir_err.is_err());

        let unreadable_file = dir.write("src/secret.sh", "#!/bin/sh\n")?;
        fs::set_permissions(&unreadable_file, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let open_err = check_no_python(&dir.path);
        fs::set_permissions(&unreadable_file, fs::Permissions::from_mode(0o644))
            .map_err(|e| e.to_string())?;
        assert!(open_err.as_ref().is_err_and(|m| m.contains("failed to open")));

        // Opening a directory succeeds on Unix while `read` fails with EISDIR.
        let read_dir_as_file = file_has_python_shebang(&dir.path);
        assert!(read_dir_as_file.as_ref().is_err_and(|m| m.contains("failed to read")));
    }

    Ok(())
}

#[test]
fn tcb_manifest_parser_and_discovery_handle_malformed_tables_and_manifest_errors()
-> Result<(), String> {
    assert!(!is_markdown_table_separator(&[]));

    let dir = HygieneTempDir::new("tcb-edge")?;
    let header = valid_tcb_header();

    // Missing table entirely.
    dir.write("docs/verification.md", &format!("{header}No table here.\n## 3. Next\n"))?;
    assert!(
        check_tcb_manifest(&dir.path)
            .as_ref()
            .is_err_and(|m| m.contains("must include a `## 2. Verus Proof Surface by Crate`"))
    );

    // Table with unrecognized header columns, then real header with blank line before separator
    // (missing separator).
    dir.write(
        "docs/verification.md",
        &format!(
            "{header}| Foo | Bar |\n| --- | --- |\n| Crate | Bound to executable by |\n\n## 3. Next\n"
        ),
    )?;
    assert!(check_tcb_manifest(&dir.path).is_err());

    // Header followed by a non-separator row with too few cells.
    dir.write(
        "docs/verification.md",
        &format!("{header}| Crate | Notes | Bound to executable by |\n| only_one |\n"),
    )?;
    assert!(
        check_tcb_manifest(&dir.path)
            .as_ref()
            .is_err_and(|m| m.contains("malformed Verus proof surface row"))
    );

    // Header where `Bound to executable by` is col 0 and `Crate` is col 2, with 2-cell row.
    dir.write(
        "docs/verification.md",
        &format!(
            "{header}| Bound to executable by | Notes | Crate |\n| --- | --- | --- |\n| a | b |\n"
        ),
    )?;
    assert!(
        check_tcb_manifest(&dir.path)
            .as_ref()
            .is_err_and(|m| m.contains("malformed Verus proof surface row"))
    );

    // Row with empty crate name.
    dir.write(
        "docs/verification.md",
        &format!(
            "{header}| Crate | Bound to executable by |\n| --- | --- |\n| `` | `exec ensures` |\n"
        ),
    )?;
    assert!(check_tcb_manifest(&dir.path).as_ref().is_err_and(|m| m.contains("empty crate name")));

    // Section ends immediately with next `## ` heading right after table row.
    dir.write(
        "docs/verification.md",
        &format!("{header}| Crate | Bound to executable by |\n| --- | --- |\n## 3. Next Section\n"),
    )?;
    assert_eq!(check_tcb_manifest(&dir.path), Ok(()));
    Ok(())
}

#[test]
fn tcb_manifest_discovery_propagates_manifest_and_io_errors() -> Result<(), String> {
    let dir = HygieneTempDir::new("tcb-discover")?;
    let header = valid_tcb_header();
    dir.write(
        "docs/verification.md",
        &format!("{header}| Crate | Bound to executable by |\n| --- | --- |\n"),
    )?;

    // `discover_all_verus_package_names`: xtask verify=false, invalid xtask TOML, unnamed xtask,
    // invalid crate TOML, unnamed crate, and unreadable files.
    dir.write("crates/non-manifest/README.md", "skip")?;
    dir.write("xtask/Cargo.toml", "[package]\nname = \"xtask\"\n")?;
    assert_eq!(discover_all_verus_package_names(&dir.path), Ok(BTreeSet::new()));

    dir.write("xtask/Cargo.toml", "[package.metadata.verus]\nverify = true\n")?;
    assert!(
        discover_all_verus_package_names(&dir.path)
            .as_ref()
            .is_err_and(|m| m.contains("missing package name"))
    );

    let xtask_toml = dir.write("xtask/Cargo.toml", "[bad")?;
    assert!(discover_all_verus_package_names(&dir.path).is_err());

    let bad_crate_dir = HygieneTempDir::new("tcb-bad-crate")?;
    bad_crate_dir
        .write("crates/unnamed/Cargo.toml", "[package.metadata.verus]\nverify = true\n")?;
    assert!(
        discover_all_verus_package_names(&bad_crate_dir.path)
            .as_ref()
            .is_err_and(|m| m.contains("missing package name"))
    );
    let bad_toml = bad_crate_dir.write("crates/unnamed/Cargo.toml", "[bad")?;
    assert!(discover_all_verus_package_names(&bad_crate_dir.path).is_err());
    bad_crate_dir.write(
        "docs/verification.md",
        &format!("{header}| Crate | Bound to executable by |\n| --- | --- |\n"),
    )?;
    assert!(check_tcb_manifest(&bad_crate_dir.path).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        fs::set_permissions(&xtask_toml, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let x_err = discover_all_verus_package_names(&dir.path);
        fs::set_permissions(&xtask_toml, fs::Permissions::from_mode(0o644))
            .map_err(|e| e.to_string())?;
        assert!(x_err.as_ref().is_err_and(|m| m.contains("failed to read")));

        fs::set_permissions(&bad_toml, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let c_err = discover_all_verus_package_names(&bad_crate_dir.path);
        fs::set_permissions(&bad_toml, fs::Permissions::from_mode(0o644))
            .map_err(|e| e.to_string())?;
        assert!(c_err.as_ref().is_err_and(|m| m.contains("failed to read")));

        let verif_md = dir.path.join("docs/verification.md");
        fs::set_permissions(&verif_md, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let m_err = check_tcb_manifest(&dir.path);
        fs::set_permissions(&verif_md, fs::Permissions::from_mode(0o644))
            .map_err(|e| e.to_string())?;
        assert!(m_err.as_ref().is_err_and(|m| m.contains("failed to read TCB manifest")));

        let crates_dir = bad_crate_dir.path.join("crates");
        fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let d_err = discover_all_verus_package_names(&bad_crate_dir.path);
        fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        assert!(d_err.as_ref().is_err_and(|m| m.contains("failed to read")));
    }

    Ok(())
}

#[test]
fn rust_hygiene_covers_crate_root_attrs_includes_lex_parse_and_dedup_paths() -> Result<(), String> {
    assert!(!is_crate_root_source(Path::new("/repo"), Path::new("/other/crates/a/src/lib.rs")));

    // Synthetic `syn::File` with an outer attribute exercises the inner-only skip in
    // `file_has_forbid_unsafe_code`.
    let parsed_item: syn::ItemStruct =
        syn::parse_str("#[allow(dead_code)] struct S;").map_err(|e| e.to_string())?;
    let mut synthetic_file: syn::File = syn::parse_str("").map_err(|e| e.to_string())?;
    synthetic_file.attrs = parsed_item.attrs;
    assert!(!file_has_forbid_unsafe_code(&synthetic_file));

    let dir = HygieneTempDir::new("rust-hygiene")?;
    let outside = HygieneTempDir::new("outside-root")?;
    let outside_rs = outside.write("lib.rs", "")?;
    assert_eq!(find_crate_manifest_dir(&outside_rs, &dir.path), None);
    assert_eq!(
        find_crate_manifest_dir(Path::new("/nonexistent-file-x"), Path::new("/nonexistent-root-x")),
        None
    );
    assert_eq!(find_crate_manifest_dir(Path::new("/"), Path::new("/")), None);
    let no_manifest_rs = dir.write("crates/demo/src/a.rs", "")?;
    assert_eq!(find_crate_manifest_dir(&no_manifest_rs, &dir.path), None);

    // Crate root with outer attr, inner name-value attr, `#![forbid(missing_docs)]` (not unsafe),
    // and `#![forbid(unsafe_code)]`, plus non-`.rs` file and `include!` / `mod` edge patterns.
    dir.write("crates/demo/Cargo.toml", "[package]\nname = \"demo\"\n")?;
    dir.write("crates/demo/src/README.md", "ignored")?;
    dir.write(
        "crates/demo/src/lib.rs",
        concat!(
            "#![doc = \"crate doc\"]\n",
            "#![forbid(missing_docs)]\n",
            "#![forbid(unsafe_code)]\n",
            "#[allow(dead_code)]\n",
            "pub struct Demo;\n",
            "pub unsafe fn noop() {}\n",
            "macro_rules! m { ($($t:tt)*) => {}; }\n",
            "m!(::include!(\"inc.rs\") include!(unknown_expr()) #[123] #() # + () #!() mod a + b mod b() pub [] foo + ());\n",
            "include!(\"inc.rs\");\n",
            "#[path = \"inc.rs\"]\n",
            "mod inc_mod;\n",
        ),
    )?;
    dir.write("crates/demo/src/inc.rs", "pub fn included() {}\n")?;
    assert_eq!(check_rust_hygiene(&dir.path), Ok(()));

    // Lex error and syn parse error in `.rs` files produce hygiene violations.
    let bad_lex = HygieneTempDir::new("bad-lex")?;
    bad_lex.write("crates/a/src/lib.rs", "#![forbid(unsafe_code)]\nlet s = \"unterminated;\n")?;
    assert!(
        check_rust_hygiene(&bad_lex.path)
            .as_ref()
            .is_err_and(|m| m.contains("failed to lex Rust source"))
    );

    let bad_parse = HygieneTempDir::new("bad-parse")?;
    bad_parse.write("crates/a/src/lib.rs", "#![forbid(unsafe_code)]\nfn broken() = ;\n")?;
    assert!(
        check_rust_hygiene(&bad_parse.path)
            .as_ref()
            .is_err_and(|m| m.contains("failed to parse Rust AST"))
    );

    // Include error propagation (missing included file) and mod-path error propagation.
    Ok(())
}

#[test]
fn rust_hygiene_propagates_include_dedup_and_unreadable_dir_errors() -> Result<(), String> {
    let bad_inc = HygieneTempDir::new("bad-inc")?;
    bad_inc.write("crates/a/src/lib.rs", "#![forbid(unsafe_code)]\ninclude!(\"missing.rs\");\n")?;
    assert!(
        check_rust_hygiene(&bad_inc.path).as_ref().is_err_and(|m| m.contains("failed to read"))
    );

    let bad_mod = HygieneTempDir::new("bad-mod")?;
    bad_mod.write(
        "crates/a/src/lib.rs",
        "#![forbid(unsafe_code)]\n#[path = \"missing_mod.rs\"]\nmod m;\n",
    )?;
    assert!(
        check_rust_hygiene(&bad_mod.path).as_ref().is_err_and(|m| m.contains("failed to read"))
    );

    // Deduplication revisited with stronger `require_forbid_unsafe` flag: `a.rs` links `lib.rs`
    // via `#[path = "lib.rs"]` (so `require_syn_file = true, require_forbid_unsafe = false`),
    // then `lib.rs` is scanned as crate root (`require_forbid_unsafe = true`). Also test
    // re-scanning a crate root with `require_forbid_unsafe = true` already recorded.
    let dedup = HygieneTempDir::new("dedup-root")?;
    dedup.write("crates/a/src/a.rs", "#[path = \"lib.rs\"] mod lib_alias;\n")?;
    dedup.write("crates/a/src/lib.rs", "pub fn missing_forbid() {}\n")?;
    assert!(
        check_rust_hygiene(&dedup.path)
            .as_ref()
            .is_err_and(|m| m.contains("missing crate-root `#![forbid(unsafe_code)]`"))
    );

    let dedup_hit = HygieneTempDir::new("dedup-hit")?;
    let hit_lib = dedup_hit.write(
        "crates/a/src/lib.rs",
        "#![forbid(unsafe_code)]\n#[path = \"lib.rs\"] mod self_alias;\n",
    )?;
    assert_eq!(check_rust_hygiene(&dedup_hit.path), Ok(()));

    // Direct re-scan with both `require_syn_file = false -> true` and `require_forbid_unsafe = true -> true`.
    let mut visited = std::collections::BTreeMap::new();
    let mut violations = Vec::new();
    let empty_ns = BTreeSet::new();
    let inc_flags = HygieneScanFlags {
        require_syn_file: false,
        require_forbid_unsafe: false,
        is_path_attr_mod: false,
    };
    let root_flags = HygieneScanFlags {
        require_syn_file: true,
        require_forbid_unsafe: true,
        is_path_attr_mod: false,
    };
    scan_rust_file_hygiene(
        &dedup_hit.path,
        &hit_lib,
        inc_flags,
        &empty_ns,
        &mut visited,
        &mut violations,
    )?;
    scan_rust_file_hygiene(
        &dedup_hit.path,
        &hit_lib,
        root_flags,
        &empty_ns,
        &mut visited,
        &mut violations,
    )?;
    scan_rust_file_hygiene(
        &dedup_hit.path,
        &hit_lib,
        root_flags,
        &empty_ns,
        &mut visited,
        &mut violations,
    )?;
    assert_eq!(violations, Vec::<String>::new());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let unreadable = HygieneTempDir::new("unreadable-rs")?;
        let crates_dir = unreadable.path.join("crates");
        fs::create_dir_all(&crates_dir).map_err(|e| e.to_string())?;
        fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let err = check_rust_hygiene(&unreadable.path);
        fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        assert!(err.as_ref().is_err_and(|m| m.contains("failed to read directory")));
    }

    Ok(())
}

#[test]
fn rust_hygiene_token_scanner_covers_namespaces_admit_verifier_trait_and_spec_edges()
-> Result<(), String> {
    // Use trees (self, rename _, rename self, glob, group), extern crate forms, and non-matching
    // macro token patterns.
    let clean_ns = concat!(
        "use other::non_verus;\n",
        "use vstd::prelude::self;\n",
        "use self;\n",
        "use vstd as _;\n",
        "use vstd::prelude::self as p;\n",
        "use self as s;\n",
        "use vstd::*;\n",
        "use vstd::{prelude, seq};\n",
        "extern crate std;\n",
        "extern crate std as _;\n",
        "extern fn default_abi() {}\n",
        "extern \"C\" fn ffi_decl() {}\n",
        "macro_rules! m { ($($t:tt)*) => {}; }\n",
        "m!(use);\n",
        "m!(extern crate);\n",
        "m!(trait Unclosed<T> where T: Copy);\n",
        "m!(\n",
        "    use 123;\n",
        "    extern crate a + ;\n",
        "    #() #!() # + []\n",
        "    x.verifier::external\n",
        "    fn verifier() {}\n",
        "    x + verifier::ok\n",
        "    let verifier::ok\n",
        "    verifier + : ok\n",
        "    verifier : + ok\n",
        "    verifier::external()\n",
        "    verifier::ok[]\n",
        "    verifier[]\n",
        "    verifier(a: b)\n",
        "    verifier(opaque, 123)\n",
        "    verifier;\n",
        "    #[coverage]\n",
        "    #[coverage[]]\n",
        "    x.coverage(off)\n",
        "    fn coverage(off)\n",
        "    let coverage(other)\n",
        "    coverage[off]\n",
        "    axiom other_ident\n",
        "    axiom;\n",
        "    trait;\n",
        "    trait Bounded<T: AsRef<U> -> V> { spec fn ok(&self); }\n",
        "    trait WithParen (x) {}\n",
        "    trait NestedBrace<T {}> {}\n",
        "    trait Semi<T>;\n",
        "    spec struct NotFn;\n",
        "    spec[checked] fn bracket_not_paren();\n",
        "    spec(checked) struct ParenNotFn;\n",
        "    spec fn expr_punct() -> int { 1 } + { 2 }\n",
        "    spec fn expr_group() -> int { 1 } (x) { 2 }\n",
        "    spec fn expr_else() -> int { 1 } else { 2 }\n",
        "    spec fn eof_decl() -> int\n",
        ");\n",
        "m!(Foo::admit());\n",
        "m!(::Foo::admit());\n",
        "mod admit { fn ok() {} }\n",
    );
    assert_eq!(find_rust_hygiene_violations(clean_ns)?, Vec::<String>::new());

    // Unmatched `>` before `::admit()`, nested `<<T, U>>`, punct/ident admit prefixes, numeric prefix,
    // and `mod admit` inside macro arguments (such as `verus!`).
    let bad_admits = concat!(
        "macro_rules! m { ($($t:tt)*) => {}; }\n",
        "m!(a > ::admit());\n",
        "m!(1::admit());\n",
        "m!(a + ::admit());\n",
        "m!(a + : admit());\n",
        "m!(a : + admit());\n",
        "m!(let admit = 1;);\n",
        "m!(mod admit {});\n",
        "fn non_macro_ident() { let admit = 1; let _ = admit; }\n",
        "m!(Foo::<Bar<Baz, Qux>>::admit());\n",
    );
    let admit_violations = find_rust_hygiene_violations(bad_admits)?;
    assert_eq!(admit_violations.len(), 9, "expected 9 admit violations: {admit_violations:?}");

    // `spec(checked) fn foo();` triggers bodiless non-trait spec fn violation.
    let bad_spec = "macro_rules! m { ($($t:tt)*) => {}; }\nm!(spec(checked) fn foo(););\n";
    let spec_violations = find_rust_hygiene_violations(bad_spec)?;
    assert_eq!(spec_violations.len(), 1);
    assert!(spec_violations[0].contains("bodiless non-trait `spec fn`"));

    // Invalid lex and invalid syn parse in `find_rust_hygiene_violations` itself.
    assert!(find_rust_hygiene_violations("let s = \"unterminated;").is_err());
    assert!(find_rust_hygiene_violations("fn broken() = ;").is_err());

    Ok(())
}

#[test]
fn tier0_isolation_and_identifier_word_helpers_cover_all_error_and_stem_branches()
-> Result<(), String> {
    assert!(parse_workspace_dependencies("[bad").is_err());
    assert!(path_targets_symbiote_crate("../symbiote-petri"));
    assert!(!path_targets_symbiote_crate("../other-crate"));
    assert!(!path_targets_symbiote_crate("crates/.."));

    let ws_deps = parse_workspace_dependencies(
        "[workspace.dependencies]\nsafe_dep = { version = \"1.0\" }\n",
    )?;
    let clean_manifest = concat!(
        "[package]\nname = \"symbiote-petri\"\n",
        "[dependencies]\n",
        "renamed = { package = \"other-pkg\", version = \"1\" }\n",
        "local = { path = \"../other-crate\" }\n",
        "safe_dep = { workspace = true }\n",
        "missing_ws = { workspace = true }\n",
        "[target]\nnot_a_table = \"ignored\"\n",
        "[target.'cfg(unix)'.dependencies]\n",
        "serde = \"1.0\"\n",
    );
    assert_eq!(find_forbidden_tier0_manifest_dep(clean_manifest, &ws_deps), Ok(None));

    // `check_tier0_isolation` edge cases: non-rs file in src, missing/bad Cargo.toml, bad root
    // Cargo.toml, and unreadable files.
    let dir = HygieneTempDir::new("tier0-edge")?;
    dir.write("Cargo.toml", "[workspace.dependencies]\n")?;
    dir.write("crates/symbiote-petri/Cargo.toml", "[package]\nname = \"symbiote-petri\"\n")?;
    dir.write("crates/symbiote-petri/src/README.md", "session")?;
    dir.write("crates/symbiote-petri/src/lib.rs", "pub struct Net;\n")?;
    assert_eq!(check_tier0_isolation(&dir.path), Ok(()));

    for banned in ["agent", "prompt", "event_log"] {
        dir.write("crates/symbiote-petri/src/lib.rs", &format!("pub struct {banned};\n"))?;
        assert!(
            check_tier0_isolation(&dir.path)
                .as_ref()
                .is_err_and(|m| m.contains(&format!("Tier 0 vocabulary leak: `{banned}`"))),
            "expected Tier 0 isolation to reject `{banned}`"
        );
    }
    dir.write("crates/symbiote-petri/src/lib.rs", "pub struct Net;\n")?;

    dir.write("crates/symbiote-petri/Cargo.toml", "[bad")?;
    assert!(
        check_tier0_isolation(&dir.path)
            .as_ref()
            .is_err_and(|m| m.contains("failed to parse Cargo.toml"))
    );

    fs::remove_file(dir.path.join("crates/symbiote-petri/Cargo.toml"))
        .map_err(|e| e.to_string())?;
    assert!(
        check_tier0_isolation(&dir.path)
            .as_ref()
            .is_err_and(|m| m.contains("failed to read Cargo.toml"))
    );

    dir.write("Cargo.toml", "[bad")?;
    assert!(check_tier0_isolation(&dir.path).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let root_toml = dir.write("Cargo.toml", "[workspace]\n")?;
        fs::set_permissions(&root_toml, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let root_err = check_tier0_isolation(&dir.path);
        fs::set_permissions(&root_toml, fs::Permissions::from_mode(0o644))
            .map_err(|e| e.to_string())?;
        assert!(root_err.as_ref().is_err_and(|m| m.contains("failed to read")));

        dir.write("crates/symbiote-petri/Cargo.toml", "[package]\nname = \"symbiote-petri\"\n")?;
        let src_rs = dir.path.join("crates/symbiote-petri/src/lib.rs");
        fs::set_permissions(&src_rs, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let src_err = check_tier0_isolation(&dir.path);
        fs::set_permissions(&src_rs, fs::Permissions::from_mode(0o644))
            .map_err(|e| e.to_string())?;
        assert!(src_err.as_ref().is_err_and(|m| m.contains("failed to read")));

        let src_dir = dir.path.join("crates/symbiote-petri/src");
        fs::set_permissions(&src_dir, fs::Permissions::from_mode(0o000))
            .map_err(|e| e.to_string())?;
        let dir_err = check_tier0_isolation(&dir.path);
        fs::set_permissions(&src_dir, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
        assert!(dir_err.as_ref().is_err_and(|m| m.contains("failed to read directory")));
    }

    // Identifier word splitting & stem matching: empty underscore parts, acronym `s` followed by
    // lowercase (`LLMsx`), vowel+`y` (`key` -> `keys`, not `keies`), and `s`/`x`/`z`/`ch`/`sh` + `es`.
    assert!(!contains_identifier_word("hello", "___"));
    assert!(contains_identifier_word("_foo__bar_", "bar"));
    assert!(contains_identifier_word("v2Session", "session"));
    assert!(!contains_identifier_word("LLMsx", "llm"));
    assert!(word_matches_stem("keys", "key"));
    assert!(!word_matches_stem("keies", "key"));
    assert!(word_matches_stem("buses", "bus"));
    assert!(!word_matches_stem("busx", "bus"));
    assert!(word_matches_stem("boxes", "box"));
    assert!(word_matches_stem("fuzzes", "fuzz"));
    assert!(word_matches_stem("batches", "batch"));
    assert!(word_matches_stem("hashes", "hash"));

    Ok(())
}
