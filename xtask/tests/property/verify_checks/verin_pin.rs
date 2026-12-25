use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{check_verin_pin_parity, check_verus_feature_forwarding, parse_crate_verus_manifest};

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
            let path = base.join(format!("symbiote-prop-verinpin-{label}-{pid}-{id}"));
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

    fn remove(&self, rel: &str) -> Result<(), TestCaseError> {
        fs::remove_file(self.path.join(rel))
            .map_err(|err| TestCaseError::fail(format!("remove_file failed: {err}")))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn sha40() -> impl Strategy<Value = String> {
    "[0-9a-f]{40}"
}

fn flip_last_hex(sha: &str) -> String {
    let last = sha.as_bytes()[39];
    let alt = if last == b'0' { '1' } else { '0' };
    format!("{}{alt}", &sha[..39])
}

fn sample_lockfile(rev: &str) -> String {
    let src = format!("git+https://github.com/dkubb/verin.git?rev={rev}#{rev}");
    format!(
        "version = 4\n\
        [[package]]\nname = \"verin\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n\
        [[package]]\nname = \"verin-core\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n\
        [[package]]\nname = \"verin-macros\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n\
        [[package]]\nname = \"verin-macros-impl\"\nversion = \"0.0.0\"\nsource = \"{src}\"\n"
    )
}

fn write_valid_pin_repo(
    dir: &PropTempDir,
    rev: &str,
) -> Result<(String, String, String), TestCaseError> {
    let root_ok = format!(
        "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\nexclude = [\"xtask\"]\n\
        [workspace.dependencies]\n\
        verin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{rev}\", default-features = false }}\n\
        serde = \"1.0\"\n\
        [patch]\nnot_a_table = \"ignored\"\n\
        [patch.crates-io]\nserde = \"1.0\"\n\
        [replace]\n\"https://example.com/other#foo:0.1.0\" = \"0.1.0\"\n\
        [target]\nbad = 1\n\
        [target.'cfg(unix)'.dependencies]\nserde = \"1.0\"\n"
    );
    let xtask_ok = format!(
        "[package]\nname = \"xtask\"\n\
        [dependencies]\n\
        verin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{rev}\", default-features = false }}\n\
        serde = \"1.0\"\n\
        [dev-dependencies]\nserde = \"1.0\"\n\
        [target]\nbad = 1\n\
        [target.'cfg(unix)'.dependencies]\nserde = \"1.0\"\n"
    );
    let member_ok = concat!(
        "[package]\nname = \"symbiote-petri\"\n",
        "[dependencies]\nverin = { workspace = true }\nserde = \"1.0\"\n",
        "[target]\nbad = 1\n",
        "[target.'cfg(unix)'.dependencies]\nverin = { workspace = true }\n",
    )
    .to_owned();
    let lock_with_non_table = format!(
        "version = 4\npackage = [\"not-a-table\", {{ name = \"verin\", version = \"0.0.0\", source = \"git+https://github.com/dkubb/verin.git?rev={rev}#{rev}\" }}]\n"
    );
    let doc_ok = format!("{rev} https://github.com/dkubb/verin.git x{rev} {rev}x {rev}");

    dir.write("Cargo.toml", &root_ok)?;
    dir.write("xtask/Cargo.toml", &xtask_ok)?;
    dir.write("crates/symbiote-petri/Cargo.toml", &member_ok)?;
    dir.write(
        "apps/symbiote/Cargo.toml",
        "[package]\nname = \"symbiote\"\n[dependencies]\nverin = { workspace = true }\n",
    )?;
    dir.write("Cargo.lock", &lock_with_non_table)?;
    dir.write("xtask/Cargo.lock", &sample_lockfile(rev))?;
    dir.write("docs/verification.md", &doc_ok)?;
    dir.write("docs/verin-feature-requests.md", &doc_ok)?;
    Ok((root_ok, xtask_ok, member_ok))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    #[test]
    fn parse_crate_verus_manifest_resolves_workspace_and_target_dependencies(
        pkg in "[a-z]{3,6}",
        verified in any::<bool>(),
    ) {
        let ws_deps: toml::Table = toml::from_str(
            "v_ws = { package = \"verin\", version = \"0.0.0\" }\n\
             v_git = { git = \"https://github.com/dkubb/verin.git\" }\n\
             plain = \"1.0\"\n",
        )
        .map_err(|e| TestCaseError::fail(e.to_string()))?;

        let manifest = format!(
            "[package]\nname = \"symbiote-{pkg}\"\n\
            [package.metadata.verus]\nverify = {verified}\n\
            [features]\nverus = [\"v_ws/verus\", \"petri?/verus\"]\n\
            [dependencies]\n\
            serde = \"1.0\"\n\
            plain = {{ workspace = true }}\n\
            missing_ws = {{ workspace = true }}\n\
            v_ws = {{ workspace = true }}\n\
            v_git = {{ workspace = true }}\n\
            petri = {{ package = \"symbiote-petri\", path = \"../symbiote-petri\", optional = true }}\n\
            [target]\nbad = 1\n\
            [target.'cfg(unix)'.dependencies]\n\
            ctx = {{ package = \"symbiote-context\", path = \"../symbiote-context\" }}\n"
        );
        let parsed = parse_crate_verus_manifest(&manifest, &ws_deps)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(parsed.package_name, format!("symbiote-{pkg}"));
        prop_assert_eq!(parsed.verus_verified, verified);
        prop_assert_eq!(parsed.verus_candidate_deps.len(), 4);
        prop_assert_eq!(
            parsed.verus_feature_entries,
            Some(vec!["v_ws/verus".to_owned(), "petri?/verus".to_owned()])
        );

        let missing_name = parse_crate_verus_manifest("[package]\n", &ws_deps).is_err();
        let bad_toml = parse_crate_verus_manifest("[package\nname = \"x\"", &ws_deps).is_err();
        prop_assert!(missing_name && bad_toml);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn verus_feature_forwarding_enforces_workspace_optional_and_verin_family_deps(
        alias in "[a-z]{3,6}",
    ) {
        let missing = PropTempDir::new("fwd-missing")?;
        let missing_err = check_verus_feature_forwarding(&missing.path).is_err();
        prop_assert!(missing_err);

        let bad_root = PropTempDir::new("fwd-bad-root")?;
        bad_root.write("Cargo.toml", "bad = = =")?;
        let bad_toml_err = check_verus_feature_forwarding(&bad_root.path).is_err();
        prop_assert!(bad_toml_err);
        bad_root.write("Cargo.toml", "[workspace]\nmembers = [\"../escape\"]\n")?;
        let escape_err = check_verus_feature_forwarding(&bad_root.path).is_err();
        prop_assert!(escape_err);

        let dir = PropTempDir::new("fwd-ok")?;
        dir.write(
            "Cargo.toml",
            &format!(
                "[workspace]\nmembers = [\"crates/*\", \"apps/*\"]\n\
                [workspace.dependencies]\n\
                {alias}_v = {{ package = \"verin\", version = \"0.0.0\" }}\n\
                {alias}_p = {{ package = \"symbiote-petri\", path = \"crates/symbiote-petri\" }}\n\
                v_git = {{ git = \"https://github.com/dkubb/verin\" }}\n"
            ),
        )?;
        dir.write(
            "crates/symbiote-petri/Cargo.toml",
            "[package]\nname = \"symbiote-petri\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n",
        )?;
        dir.write(
            "crates/symbiote-unverified/Cargo.toml",
            "[package]\nname = \"symbiote-unverified\"\n[dependencies]\nsymbiote-petri = { path = \"../symbiote-petri\" }\n",
        )?;
        dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            &format!(
                "[package]\nname = \"symbiote-atlas\"\n\
                [package.metadata.verus]\nverify = true\n\
                [features]\nverus = [\"{alias}_v/verus\", \"{alias}_p?/verus\", \"v_git/verus\"]\n\
                [dependencies]\n\
                {alias}_v = {{ workspace = true }}\n\
                {alias}_p = {{ workspace = true, optional = true }}\n\
                v_git = {{ workspace = true }}\n\
                symbiote-unverified = {{ path = \"../symbiote-unverified\" }}\n"
            ),
        )?;
        // Passes both before and after xtask/Cargo.toml exists.
        prop_assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));
        dir.write(
            "xtask/Cargo.toml",
            "[package]\nname = \"xtask\"\n[package.metadata.verus]\nverify = true\n[features]\nverus = [\"verin/verus\"]\n[dependencies]\nverin = { version = \"0.0.0\" }\n",
        )?;
        prop_assert_eq!(check_verus_feature_forwarding(&dir.path), Ok(()));

        // Omitting forwarding for verified dependency fails.
        dir.write(
            "crates/symbiote-atlas/Cargo.toml",
            &format!(
                "[package]\nname = \"symbiote-atlas\"\n\
                [package.metadata.verus]\nverify = true\n\
                [dependencies]\n\
                {alias}_p = {{ workspace = true }}\n"
            ),
        )?;
        let omit_err = check_verus_feature_forwarding(&dir.path).is_err();
        prop_assert!(omit_err);

        // xtask already listed in workspace members is not duplicated, and bad member fails.
        dir.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\", \"xtask\"]\n")?;
        dir.write("crates/symbiote-atlas/Cargo.toml", "[package]\n")?;
        let no_name_err = check_verus_feature_forwarding(&dir.path).is_err();
        prop_assert!(no_name_err);
        dir.write_bytes("crates/symbiote-atlas/Cargo.toml", &[0xff])?;
        let utf8_err = check_verus_feature_forwarding(&dir.path).is_err();
        prop_assert!(utf8_err);
    }

    #[test]
    fn verin_pin_parity_validates_manifests_overrides_lockfiles_and_docs(rev in sha40()) {
        let other_rev = flip_last_hex(&rev);
        let empty = PropTempDir::new("pin-empty")?;
        let empty_err = check_verin_pin_parity(&empty.path).is_err();
        prop_assert!(empty_err);

        let dir = PropTempDir::new("pin")?;
        let (root_ok, xtask_ok, member_ok) = write_valid_pin_repo(&dir, &rev)?;
        prop_assert_eq!(check_verin_pin_parity(&dir.path), Ok(()));

        // Root manifest failure matrix.
        let bad_roots = [
            "bad = = =\n".to_owned(),
            format!("{root_ok}\n# .tools/verin-pin\n"),
            "[workspace]\nmembers = [\"crates/*\"]\n".to_owned(),
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nserde = \"1.0\"\n".to_owned(),
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nverin = \"0.0.0\"\n".to_owned(),
            format!("[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://example.com/x.git\", rev = \"{rev}\", default-features = false }}\n"),
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nverin = { git = \"https://github.com/dkubb/verin.git\", default-features = false }\n".to_owned(),
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nverin = { git = \"https://github.com/dkubb/verin.git\", rev = \"125026e\", default-features = false }\n".to_owned(),
            format!("[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{rev}\", branch = \"main\", default-features = false }}\n"),
            format!("[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{rev}\" }}\n"),
            format!("[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{rev}\", default-features = false }}\nverin-core = {{ git = \"https://github.com/dkubb/verin\", branch = \"main\" }}\n"),
            format!("{root_ok}\n[dependencies]\nverin = \"0.0.0\"\n"),
            format!("{root_ok}\n[target.'cfg(windows)'.dependencies]\nverin = \"0.0.0\"\n"),
            format!("{root_ok}\n[patch.\"https://github.com/dkubb/verin.git\"]\nverin = {{ path = \"../v\" }}\n"),
            format!("{root_ok}\n[patch.crates-io]\nverin-core = {{ path = \"../v\" }}\n"),
            format!("{root_ok}\n[patch.crates-io]\nvm = {{ package = \"verin-macros\", path = \"../v\" }}\n"),
            format!("{root_ok}\n[patch.crates-io]\nfoo = {{ git = \"https://github.com/dkubb/verin\", branch = \"main\" }}\n"),
            format!("[workspace]\nmembers = [\"../escape\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{rev}\", default-features = false }}\n"),
        ];
        for bad_root in bad_roots {
            dir.write("Cargo.toml", &bad_root)?;
            let is_err = check_verin_pin_parity(&dir.path).is_err();
            prop_assert!(is_err);
        }
        // Patch and replace override variants on clean root_base (avoid duplicate table headers).
        let root_base = format!(
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{rev}\", default-features = false }}\n"
        );
        for override_block in [
            "[patch.\"https://github.com/dkubb/verin.git\"]\nverin = { path = \"../v\" }\n",
            "[patch.crates-io]\nverin-core = { path = \"../v\" }\n",
            "[patch.crates-io]\nvm = { package = \"verin-macros\", path = \"../v\" }\n",
            "[patch.crates-io]\nfoo = { git = \"https://github.com/dkubb/verin\", branch = \"main\" }\n",
            "[replace]\n\"verin:0.0.0\" = { path = \"../v\" }\n",
            "[replace]\n\"https://github.com/dkubb/verin.git#foo:0.1.0\" = \"0.1.0\"\n",
            "[replace]\n\"https://example.com/other#verin:0.1.0\" = \"0.1.0\"\n",
            "[replace]\n\"https://example.com/other#foo:0.1.0\" = { package = \"verin\", path = \"../v\" }\n",
        ] {
            dir.write("Cargo.toml", &format!("{root_base}{override_block}"))?;
            let is_err = check_verin_pin_parity(&dir.path).is_err();
            prop_assert!(is_err);
        }
        dir.write("Cargo.toml", &root_ok)?;

        // Valid xtask without [target] table also passes.
        dir.write(
            "xtask/Cargo.toml",
            &format!(
                "[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{rev}\", default-features = false }}\n"
            ),
        )?;
        prop_assert_eq!(check_verin_pin_parity(&dir.path), Ok(()));

        // xtask manifest failure matrix.
        dir.remove("xtask/Cargo.toml")?;
        let missing_xtask = check_verin_pin_parity(&dir.path).is_err();
        prop_assert!(missing_xtask);
        for bad_xtask in [
            "bad = = =\n".to_owned(),
            format!("{xtask_ok}\n# .tools/verin-pin\n"),
            format!("{xtask_ok}\n[patch.\"https://github.com/dkubb/verin.git\"]\nverin = {{ path = \"../v\" }}\n"),
            "[package]\nname = \"xtask\"\n".to_owned(),
            "[package]\nname = \"xtask\"\n[dependencies]\nserde = \"1.0\"\n".to_owned(),
            "[package]\nname = \"xtask\"\n[dependencies]\nverin = \"0.0.0\"\n".to_owned(),
            format!("[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{other_rev}\", default-features = false }}\n"),
            format!("{xtask_ok}\n[target.'cfg(windows)'.dependencies]\nverin = \"0.0.0\"\n"),
            format!("[package]\nname = \"xtask\"\n[dependencies]\nverin = {{ git = \"https://github.com/dkubb/verin.git\", rev = \"{rev}\", default-features = false }}\nverin-core = {{ git = \"https://github.com/dkubb/verin\" }}\n"),
        ] {
            dir.write("xtask/Cargo.toml", &bad_xtask)?;
            let is_err = check_verin_pin_parity(&dir.path).is_err();
            prop_assert!(is_err);
        }
        dir.write("xtask/Cargo.toml", &xtask_ok)?;

        // Member manifest failure matrix.
        dir.write_bytes("crates/symbiote-petri/Cargo.toml", &[0xff])?;
        let member_utf8 = check_verin_pin_parity(&dir.path).is_err();
        prop_assert!(member_utf8);
        for bad_member in [
            "bad = = =\n",
            "[package]\nname = \"symbiote-petri\"\n# .tools/verin-pin\n",
            "[package]\nname = \"symbiote-petri\"\n[patch.\"https://github.com/dkubb/verin.git\"]\nverin = { path = \"../v\" }\n",
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nv = { package = \"verin\", workspace = true }\n",
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = \"0.0.0\"\n",
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { git = \"https://github.com/dkubb/verin.git\" }\n",
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true, path = \"../v\" }\n",
            "[package]\nname = \"symbiote-petri\"\n[dependencies]\nverin = { workspace = true, default-features = true }\n",
            "[package]\nname = \"symbiote-petri\"\n[target.'cfg(unix)'.dependencies]\nverin = \"0.0.0\"\n",
        ] {
            dir.write("crates/symbiote-petri/Cargo.toml", bad_member)?;
            let is_err = check_verin_pin_parity(&dir.path).is_err();
            prop_assert!(is_err);
        }
        dir.write("crates/symbiote-petri/Cargo.toml", &member_ok)?;

        // Lockfile failure matrix.
        for bad_lock in [
            "bad = = =\n".to_owned(),
            "version = 4\n".to_owned(),
            "version = 4\n[[package]]\nname = \"verin\"\nversion = \"0.0.0\"\n".to_owned(),
            sample_lockfile(&other_rev),
            "version = 4\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\n".to_owned(),
        ] {
            dir.write("Cargo.lock", &bad_lock)?;
            let is_err = check_verin_pin_parity(&dir.path).is_err();
            prop_assert!(is_err);
        }
        dir.remove("Cargo.lock")?;
        let missing_lock = check_verin_pin_parity(&dir.path).is_err();
        prop_assert!(missing_lock);
        dir.write("Cargo.lock", &sample_lockfile(&rev))?;

        // Docs failure matrix.
        for bad_doc in [
            format!("https://github.com/dkubb/verin.git .tools/verin-pin {rev}"),
            format!("rev `{rev}`"),
            format!("https://github.com/dkubb/verin.git x{rev} {rev}x {other_rev}"),
        ] {
            dir.write("docs/verification.md", &bad_doc)?;
            let is_err = check_verin_pin_parity(&dir.path).is_err();
            prop_assert!(is_err);
        }
        dir.remove("docs/verification.md")?;
        let missing_doc = check_verin_pin_parity(&dir.path).is_err();
        prop_assert!(missing_doc);
    }
}
