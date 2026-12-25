use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    CompositionRootAllowance, ConcreteRealWorldPort, ExemptPortImplementation,
    check_composition_root_isolation, check_composition_root_isolation_with,
    check_composition_root_isolation_with_classification,
};
use crate::domain::PublicTraitKind;
use crate::verify_checks::port_parity::PublicTraitManifestEntry;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new(label: &str) -> Result<Self, TestCaseError> {
        let pid = std::process::id();
        let base = std::env::temp_dir();
        for _ in 0..64 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-prop-croot-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(TestCaseError::fail(format!(
                        "failed to create temp dir `{}`: {err}",
                        path.display()
                    )));
                }
            }
        }
        Err(TestCaseError::fail("exhausted temp dir attempts"))
    }

    fn write(&self, rel: &str, content: &str) -> Result<(), TestCaseError> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| TestCaseError::fail(err.to_string()))?;
        }
        fs::write(&target, content).map_err(|err| TestCaseError::fail(err.to_string()))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn setup_port_classification_fixture(label: &str) -> Result<PropTempDir, TestCaseError> {
    let dir = PropTempDir::new(label)?;
    dir.write("crates/symbiote-runtime/Cargo.toml", "[package]\nname = \"symbiote-runtime\"\n")?;
    dir.write(
        "crates/symbiote-runtime/src/lib.rs",
        "pub mod artifact_store;\npub mod file_store;\npub use artifact_store::{ArtifactStore, InMemoryArtifactStore};\npub use file_store::FileArtifactStore;\n",
    )?;
    dir.write(
        "crates/symbiote-runtime/src/artifact_store.rs",
        concat!(
            "pub trait ArtifactStore { fn put(&self); }\n",
            "pub struct InMemoryArtifactStore;\n",
            "impl ArtifactStore for InMemoryArtifactStore { fn put(&self) {} }\n",
            "impl<A: ArtifactStore + ?Sized> ArtifactStore for &A { fn put(&self) {} }\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-runtime/src/file_store.rs",
        "mod artifact;\npub use self::artifact::FileArtifactStore;\n",
    )?;
    dir.write(
        "crates/symbiote-runtime/src/file_store/artifact.rs",
        concat!(
            "use crate::artifact_store::ArtifactStore;\n",
            "pub struct FileArtifactStore;\n",
            "impl FileArtifactStore { pub fn open(_dir: &str) -> Self { Self } }\n",
            "impl ArtifactStore for FileArtifactStore { fn put(&self) {} }\n",
        ),
    )?;
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        "use symbiote_runtime::ArtifactStore;\npub struct SimArtifactStore;\nimpl ArtifactStore for SimArtifactStore { fn put(&self) {} }\n",
    )?;
    dir.write("crates/demo-consumer/Cargo.toml", "[package]\nname = \"demo-consumer\"\n")?;
    dir.write("crates/demo-consumer/src/lib.rs", "pub fn ok() {}\n")?;
    dir.write("apps/demo-app/Cargo.toml", "[package]\nname = \"demo-app\"\n")?;
    dir.write(
        "apps/demo-app/src/lib.rs",
        "use symbiote_runtime::FileArtifactStore;\npub fn wire() { let _ = FileArtifactStore::open(\"x\"); }\n",
    )?;
    Ok(dir)
}

const PORT_MANIFEST: &[PublicTraitManifestEntry] = &[PublicTraitManifestEntry {
    crate_name: "symbiote-runtime",
    trait_name: "ArtifactStore",
    kind: PublicTraitKind::Port,
}];

const CONCRETE_PORTS: &[ConcreteRealWorldPort] = &[ConcreteRealWorldPort {
    crate_name: "symbiote-runtime",
    type_name: "FileArtifactStore",
    defining_file: "crates/symbiote-runtime/src/file_store/artifact.rs",
    implemented_ports: &["ArtifactStore"],
}];

const EXEMPT_IMPLS: &[ExemptPortImplementation] = &[ExemptPortImplementation {
    crate_name: "symbiote-runtime",
    type_name: "InMemoryArtifactStore",
    port_trait: "ArtifactStore",
    rationale: "in-memory store with no disk I/O",
}];

const ALLOWLIST: &[CompositionRootAllowance] = &[CompositionRootAllowance {
    rel_file: "apps/demo-app/src/lib.rs",
    allowed_ports: &["FileArtifactStore"],
}];

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn manifest_allowlist_and_classification_tables_reject_every_inconsistency(
        type_suffix in "[A-Z][a-z]{2,6}",
    ) {
        // Wrapper `check_composition_root_isolation` fails closed on empty dir.
        let empty = PropTempDir::new("empty")?;
        let top_err = check_composition_root_isolation(&empty.path);
        prop_assert!(top_err.is_err());

        let dir = setup_port_classification_fixture("tables")?;

        // Valid baseline passes with and without port_manifest.
        let ok_full = check_composition_root_isolation_with_classification(
            &dir.path,
            CONCRETE_PORTS,
            ALLOWLIST,
            PORT_MANIFEST,
            EXEMPT_IMPLS,
        );
        prop_assert_eq!(ok_full, Ok(()));

        let ok_no_manifest = check_composition_root_isolation_with_classification(
            &dir.path,
            CONCRETE_PORTS,
            ALLOWLIST,
            &[],
            EXEMPT_IMPLS,
        );
        prop_assert_eq!(ok_no_manifest, Ok(()));

        let ok_simple = check_composition_root_isolation_with(&dir.path, CONCRETE_PORTS, ALLOWLIST);
        prop_assert_eq!(ok_simple, Ok(()));

        // Duplicate concrete port, unknown implemented_ports, duplicate implemented_ports fail.
        let dup_concrete = [CONCRETE_PORTS[0], CONCRETE_PORTS[0]];
        let res_dup_c = check_composition_root_isolation_with_classification(
            &dir.path,
            &dup_concrete,
            ALLOWLIST,
            PORT_MANIFEST,
            EXEMPT_IMPLS,
        );
        prop_assert!(res_dup_c.is_err());

        let unk_trait = [ConcreteRealWorldPort {
            implemented_ports: &["NonExistentPort"],
            ..CONCRETE_PORTS[0]
        }];
        let res_unk_t = check_composition_root_isolation_with_classification(
            &dir.path,
            &unk_trait,
            ALLOWLIST,
            PORT_MANIFEST,
            EXEMPT_IMPLS,
        );
        prop_assert!(res_unk_t.is_err());

        let dup_trait = [ConcreteRealWorldPort {
            implemented_ports: &["ArtifactStore", "ArtifactStore"],
            ..CONCRETE_PORTS[0]
        }];
        let res_dup_t = check_composition_root_isolation_with_classification(
            &dir.path,
            &dup_trait,
            ALLOWLIST,
            PORT_MANIFEST,
            EXEMPT_IMPLS,
        );
        prop_assert!(res_dup_t.is_err());

        // Exempt table errors: empty rationale, unknown trait, conflict with concrete, duplicate, stale.
        let bad_exempt_cases: &[&[ExemptPortImplementation]] = &[
            &[ExemptPortImplementation { rationale: "   ", ..EXEMPT_IMPLS[0] }],
            &[ExemptPortImplementation { port_trait: "GhostPort", ..EXEMPT_IMPLS[0] }],
            &[
                EXEMPT_IMPLS[0],
                ExemptPortImplementation {
                    type_name: "FileArtifactStore",
                    ..EXEMPT_IMPLS[0]
                },
            ],
            &[EXEMPT_IMPLS[0], EXEMPT_IMPLS[0]],
            &[
                EXEMPT_IMPLS[0],
                ExemptPortImplementation {
                    type_name: "GhostStore",
                    ..EXEMPT_IMPLS[0]
                },
            ],
        ];
        for bad_exempt in bad_exempt_cases {
            let res = check_composition_root_isolation_with_classification(
                &dir.path,
                CONCRETE_PORTS,
                ALLOWLIST,
                PORT_MANIFEST,
                bad_exempt,
            );
            prop_assert!(res.is_err());
        }

        // Allowlist errors: unknown port, duplicate entry, stale entry.
        let bad_allow_cases: &[&[CompositionRootAllowance]] = &[
            &[CompositionRootAllowance {
                rel_file: "apps/demo-app/src/lib.rs",
                allowed_ports: &["GhostPort"],
            }],
            &[CompositionRootAllowance {
                rel_file: "apps/demo-app/src/lib.rs",
                allowed_ports: &["FileArtifactStore", "FileArtifactStore"],
            }],
            &[
                ALLOWLIST[0],
                CompositionRootAllowance {
                    rel_file: "crates/demo-consumer/src/lib.rs",
                    allowed_ports: &["FileArtifactStore"],
                },
            ],
        ];
        for bad_allow in bad_allow_cases {
            let res = check_composition_root_isolation_with_classification(
                &dir.path,
                CONCRETE_PORTS,
                bad_allow,
                PORT_MANIFEST,
                EXEMPT_IMPLS,
            );
            prop_assert!(res.is_err());
        }

        // Unclassified non-sim port impl fails closed.
        dir.write(
            "crates/demo-consumer/src/lib.rs",
            &format!(
                "use symbiote_runtime::ArtifactStore;\npub struct Unclassified{type_suffix};\nimpl ArtifactStore for Unclassified{type_suffix} {{ fn put(&self) {{}} }}\n"
            ),
        )?;
        let unclass_err = check_composition_root_isolation_with_classification(
            &dir.path,
            CONCRETE_PORTS,
            ALLOWLIST,
            PORT_MANIFEST,
            EXEMPT_IMPLS,
        );
        let is_unclass = unclass_err
            .as_ref()
            .is_err_and(|m| m.contains("unclassified concrete port implementation"));
        prop_assert!(is_unclass);

        // Stale concrete implemented_ports fails when impl is removed.
        dir.write("crates/demo-consumer/src/lib.rs", "pub fn ok() {}\n")?;
        dir.write(
            "crates/symbiote-runtime/src/file_store/artifact.rs",
            "pub struct FileArtifactStore;\nimpl FileArtifactStore { pub fn open(_dir: &str) -> Self { Self } }\n",
        )?;
        let stale_c = check_composition_root_isolation_with_classification(
            &dir.path,
            CONCRETE_PORTS,
            ALLOWLIST,
            PORT_MANIFEST,
            EXEMPT_IMPLS,
        );
        let is_stale_c = stale_c
            .as_ref()
            .is_err_and(|m| m.contains("stale `CONCRETE_REAL_WORLD_PORTS`"));
        prop_assert!(is_stale_c);
    }

    #[test]
    fn catalog_port_trait_and_directory_io_errors_propagate_cleanly(
        _seed in 0u8..4,
    ) {
        let dir = setup_port_classification_fixture("io-err")?;

        // Unreadable src/bin in consumer crate triggers collect_crate_entry_files error.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            dir.write("crates/demo-consumer/src/bin/tool.rs", "fn main() {}\n")?;
            let bin_dir = dir.path.join("crates/demo-consumer/src/bin");
            fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o000))
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let res = check_composition_root_isolation_with_classification(
                &dir.path,
                CONCRETE_PORTS,
                ALLOWLIST,
                PORT_MANIFEST,
                EXEMPT_IMPLS,
            );
            fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o755))
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            prop_assert!(res.is_err());
        }

        // Malformed lib.rs triggers `build_concrete_port_catalog?` and `build_port_trait_catalog?`.
        dir.write("crates/symbiote-runtime/src/lib.rs", "fn broken( {")?;
        let cat_err = check_composition_root_isolation_with_classification(
            &dir.path,
            CONCRETE_PORTS,
            ALLOWLIST,
            PORT_MANIFEST,
            EXEMPT_IMPLS,
        );
        prop_assert!(cat_err.is_err());

        let trait_err = check_composition_root_isolation_with_classification(
            &dir.path,
            &[],
            &[],
            PORT_MANIFEST,
            &[],
        );
        prop_assert!(trait_err.is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let crates_dir = dir.path.join("crates");
            fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o000))
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            let disc_err = check_composition_root_isolation_with_classification(
                &dir.path,
                &[],
                &[],
                &[],
                &[],
            );
            fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o755))
                .map_err(|err| TestCaseError::fail(err.to_string()))?;
            prop_assert!(disc_err.is_err());
        }
    }
}
