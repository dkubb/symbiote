use super::*;

#[test]
fn concrete_port_manifests_are_sorted_and_unique() {
    for pair in super::CONCRETE_REAL_WORLD_PORTS.windows(2) {
        let a = (pair[0].crate_name, pair[0].type_name);
        let b = (pair[1].crate_name, pair[1].type_name);
        assert!(a < b, "CONCRETE_REAL_WORLD_PORTS unsorted or duplicate: `{a:?}` >= `{b:?}`");
    }
    for entry in super::CONCRETE_REAL_WORLD_PORTS {
        for pair in entry.implemented_ports.windows(2) {
            assert!(
                pair[0] < pair[1],
                "implemented_ports for `{}::{}` unsorted: `{}` >= `{}`",
                entry.crate_name,
                entry.type_name,
                pair[0],
                pair[1]
            );
        }
    }
    for pair in super::EXEMPT_PORT_IMPLEMENTATIONS.windows(2) {
        let a = (pair[0].crate_name, pair[0].type_name, pair[0].port_trait);
        let b = (pair[1].crate_name, pair[1].type_name, pair[1].port_trait);
        assert!(a < b, "EXEMPT_PORT_IMPLEMENTATIONS unsorted or duplicate: `{a:?}` >= `{b:?}`");
    }
    for pair in super::COMPOSITION_ROOT_ALLOWLIST.windows(2) {
        assert!(
            pair[0].rel_file < pair[1].rel_file,
            "COMPOSITION_ROOT_ALLOWLIST unsorted: `{}` >= `{}`",
            pair[0].rel_file,
            pair[1].rel_file
        );
    }
    for entry in super::COMPOSITION_ROOT_ALLOWLIST {
        for pair in entry.allowed_ports.windows(2) {
            assert!(
                pair[0] < pair[1],
                "allowed_ports for `{}` unsorted: `{}` >= `{}`",
                entry.rel_file,
                pair[0],
                pair[1]
            );
        }
    }
}

#[test]
fn composition_root_isolation_rejects_non_root_construction_and_allows_roots_and_tests()
-> Result<(), String> {
    let dir = setup_composition_root_fixture("composition-root-isolation")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    assert_eq!(
        super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist),
        Ok(())
    );

    for (label, snippet, expected_port) in [
        (
            "associated constructor",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::new(); }\n",
            "demo-rt::SystemClock",
        ),
        (
            "qualified constructor",
            "pub fn bad() { let _ = demo_cli::StdProcessRunner::new(); }\n",
            "demo-cli::StdProcessRunner",
        ),
        (
            "unit struct expression",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock; }\n",
            "demo-rt::SystemClock",
        ),
        (
            "aliased import",
            "use demo_rt::SystemClock as Clock;\npub fn bad() { let _ = Clock::new(); }\n",
            "demo-rt::SystemClock",
        ),
        (
            "type alias",
            "type MyRunner = demo_cli::StdProcessRunner;\npub fn bad() { let _ = MyRunner::new(); }\n",
            "demo-cli::StdProcessRunner",
        ),
        (
            "out-of-order chained type aliases",
            "type A = B;\ntype B = demo_rt::SystemClock;\npub fn bad() { let _ = A::new(); }\n",
            "demo-rt::SystemClock",
        ),
        (
            "out-of-order chained type aliases through glob",
            "use demo_rt::*;\ntype A = B;\ntype B = SystemClock;\npub fn bad() { let _ = A::new(); }\n",
            "demo-rt::SystemClock",
        ),
        (
            "qualified self trait default",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = <SystemClock as Default>::default(); }\n",
            "demo-rt::SystemClock",
        ),
        (
            "glob multi-segment associated constructor",
            "use demo_rt::*;\npub fn bad() { let _ = SystemClock::new(); }\n",
            "demo-rt::SystemClock",
        ),
        (
            "direct super path expression",
            "use demo_rt::SystemClock as Real;\nmod child { pub fn bad() { let _ = super::Real::new(); } }\n",
            "demo-rt::SystemClock",
        ),
        (
            "macro argument",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = vec![SystemClock::new()]; }\n",
            "demo-rt::SystemClock",
        ),
        (
            "repeat-form macro argument",
            "pub fn bad() { let _ = vec![demo_rt::SystemClock::new(); 2]; }\n",
            "demo-rt::SystemClock",
        ),
        (
            "matches macro expression argument",
            "pub fn bad() { let _ = matches!(demo_rt::SystemClock::new(), _); }\n",
            "demo-rt::SystemClock",
        ),
    ] {
        dir.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition-root check"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains(expected_port),
            "case `{label}` expected path and `{expected_port}`, got: {err}"
        );
    }

    Ok(())
}

#[test]
fn composition_root_isolation_rejects_file_artifact_store_construction_outside_roots()
-> Result<(), String> {
    let dir = TempDir::new("composition-root-file-artifact-store")?;
    dir.write("crates/symbiote-runtime/Cargo.toml", "[package]\nname = \"symbiote-runtime\"\n")?;
    dir.write(
        "crates/symbiote-runtime/src/lib.rs",
        "pub mod artifact_store;\npub mod file_store;\npub use artifact_store::ArtifactStore;\npub use file_store::FileArtifactStore;\n",
    )?;
    dir.write(
        "crates/symbiote-runtime/src/artifact_store.rs",
        "pub trait ArtifactStore { fn put(&self); }\n",
    )?;
    dir.write(
        "crates/symbiote-runtime/src/file_store.rs",
        concat!(
            "mod artifact;\n",
            "pub use self::artifact::FileArtifactStore;\n",
            "pub struct SessionPersistence;\n",
            "impl SessionPersistence {\n",
            "    pub fn open_artifact_store(&self) -> FileArtifactStore { FileArtifactStore::open(\"x\") }\n",
            "    pub fn open_readonly_artifact_store(&self) -> FileArtifactStore { FileArtifactStore::open_readonly(\"x\") }\n",
            "}\n",
        ),
    )?;
    dir.write(
        "crates/symbiote-runtime/src/file_store/artifact.rs",
        concat!(
            "use crate::artifact_store::ArtifactStore;\n",
            "pub struct FileArtifactStore;\n",
            "impl FileArtifactStore {\n",
            "    pub fn open(_dir: &str) -> Self { Self }\n",
            "    pub fn open_readonly(_dir: &str) -> Self { Self }\n",
            "}\n",
            "impl ArtifactStore for FileArtifactStore { fn put(&self) {} }\n",
        ),
    )?;
    dir.write("crates/demo-consumer/Cargo.toml", "[package]\nname = \"demo-consumer\"\n")?;
    dir.write("crates/demo-consumer/src/lib.rs", "pub fn noop() {}\n")?;

    let concrete = [super::ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileArtifactStore",
        defining_file: "crates/symbiote-runtime/src/file_store/artifact.rs",
        implemented_ports: &["ArtifactStore"],
    }];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "crates/symbiote-runtime/src/file_store.rs",
        allowed_ports: &["FileArtifactStore"],
    }];

    assert_eq!(
        super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist),
        Ok(())
    );

    for (label, snippet) in [
        (
            "FileArtifactStore::open",
            "use symbiote_runtime::FileArtifactStore;\npub fn bad() { let _ = FileArtifactStore::open(\"x\"); }\n",
        ),
        (
            "FileArtifactStore::open_readonly",
            "pub fn bad() { let _ = symbiote_runtime::FileArtifactStore::open_readonly(\"x\"); }\n",
        ),
    ] {
        dir.write("crates/demo-consumer/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` outside composition roots to fail"))?;
        assert!(
            err.contains("crates/demo-consumer/src/lib.rs")
                && err.contains("symbiote-runtime::FileArtifactStore"),
            "case `{label}` unexpected error: {err}"
        );
    }

    assert!(
        super::CONCRETE_REAL_WORLD_PORTS.iter().any(|entry| {
            entry.crate_name == "symbiote-runtime"
                && entry.type_name == "FileArtifactStore"
                && entry.defining_file == "crates/symbiote-runtime/src/file_store/artifact.rs"
                && entry.implemented_ports == ["ArtifactStore"]
        }),
        "FileArtifactStore must be registered in CONCRETE_REAL_WORLD_PORTS"
    );

    Ok(())
}

fn setup_port_classification_fixture(label: &str) -> Result<TempDir, String> {
    let dir = TempDir::new(label)?;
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
    // Simulator implementations in `symbiote-sim` are excluded from non-sim classification.
    dir.write("crates/symbiote-sim/Cargo.toml", "[package]\nname = \"symbiote-sim\"\n")?;
    dir.write(
        "crates/symbiote-sim/src/lib.rs",
        concat!(
            "use symbiote_runtime::ArtifactStore;\n",
            "pub struct SimArtifactStore;\n",
            "impl ArtifactStore for SimArtifactStore { fn put(&self) {} }\n",
        ),
    )?;
    dir.write("crates/demo-consumer/Cargo.toml", "[package]\nname = \"demo-consumer\"\n")?;
    dir.write("crates/demo-consumer/src/lib.rs", "pub fn ok() {}\n")?;
    Ok(dir)
}

#[test]
fn composition_root_isolation_rejects_unclassified_non_sim_port_impl() -> Result<(), String> {
    let dir = setup_port_classification_fixture("composition-root-unclassified-port")?;
    let port_manifest = [super::PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "ArtifactStore",
        kind: super::PublicTraitKind::Port,
    }];
    let concrete = [super::ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileArtifactStore",
        defining_file: "crates/symbiote-runtime/src/file_store/artifact.rs",
        implemented_ports: &["ArtifactStore"],
    }];
    let exempt = [super::ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "InMemoryArtifactStore",
        port_trait: "ArtifactStore",
        rationale: "in-memory store with no disk I/O",
    }];

    assert_eq!(
        super::check_composition_root_isolation_with_classification(
            &dir.path,
            &concrete,
            &[],
            &port_manifest,
            &exempt,
        ),
        Ok(())
    );

    dir.write(
        "crates/demo-consumer/src/lib.rs",
        concat!(
            "use symbiote_runtime::ArtifactStore;\n",
            "pub struct UnclassifiedStore;\n",
            "impl ArtifactStore for UnclassifiedStore { fn put(&self) {} }\n",
        ),
    )?;
    let unclassified_err = super::check_composition_root_isolation_with_classification(
        &dir.path,
        &concrete,
        &[],
        &port_manifest,
        &exempt,
    )
    .err()
    .ok_or_else(|| "expected unclassified port impl to fail".to_owned())?;
    assert!(
        unclassified_err.contains("unclassified concrete port implementation")
            && unclassified_err.contains("demo-consumer::UnclassifiedStore")
            && unclassified_err.contains("ArtifactStore"),
        "unexpected error for unclassified impl: {unclassified_err}"
    );
    Ok(())
}

#[test]
fn composition_root_isolation_rejects_stale_and_conflicting_port_classifications()
-> Result<(), String> {
    let dir = setup_port_classification_fixture("composition-root-stale-port")?;
    let port_manifest = [super::PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "ArtifactStore",
        kind: super::PublicTraitKind::Port,
    }];
    let concrete = [super::ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileArtifactStore",
        defining_file: "crates/symbiote-runtime/src/file_store/artifact.rs",
        implemented_ports: &["ArtifactStore"],
    }];
    let exempt = [super::ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "InMemoryArtifactStore",
        port_trait: "ArtifactStore",
        rationale: "in-memory store with no disk I/O",
    }];

    let stale_exempt = [
        exempt[0],
        super::ExemptPortImplementation {
            crate_name: "symbiote-runtime",
            type_name: "GhostArtifactStore",
            port_trait: "ArtifactStore",
            rationale: "stale test entry",
        },
    ];
    let stale_exempt_err = super::check_composition_root_isolation_with_classification(
        &dir.path,
        &concrete,
        &[],
        &port_manifest,
        &stale_exempt,
    )
    .err()
    .ok_or_else(|| "expected stale EXEMPT_PORT_IMPLEMENTATIONS entry to fail".to_owned())?;
    assert!(
        stale_exempt_err.contains("stale `EXEMPT_PORT_IMPLEMENTATIONS`")
            && stale_exempt_err.contains("GhostArtifactStore"),
        "unexpected error for stale exempt entry: {stale_exempt_err}"
    );

    let conflicting_exempt = [
        exempt[0],
        super::ExemptPortImplementation {
            crate_name: "symbiote-runtime",
            type_name: "FileArtifactStore",
            port_trait: "ArtifactStore",
            rationale: "conflicting entry",
        },
    ];
    let conflict_err = super::check_composition_root_isolation_with_classification(
        &dir.path,
        &concrete,
        &[],
        &port_manifest,
        &conflicting_exempt,
    )
    .err()
    .ok_or_else(|| "expected conflicting port classification to fail".to_owned())?;
    assert!(
        conflict_err.contains("conflicting port classification")
            && conflict_err.contains("FileArtifactStore"),
        "unexpected error for conflicting entry: {conflict_err}"
    );

    dir.write(
        "crates/symbiote-runtime/src/file_store/artifact.rs",
        "pub struct FileArtifactStore;\nimpl FileArtifactStore { pub fn open(_dir: &str) -> Self { Self } }\n",
    )?;
    let stale_concrete_err = super::check_composition_root_isolation_with_classification(
        &dir.path,
        &concrete,
        &[],
        &port_manifest,
        &exempt,
    )
    .err()
    .ok_or_else(|| "expected stale CONCRETE_REAL_WORLD_PORTS impl entry to fail".to_owned())?;
    assert!(
        stale_concrete_err.contains("stale `CONCRETE_REAL_WORLD_PORTS`")
            && stale_concrete_err.contains("FileArtifactStore")
            && stale_concrete_err.contains("ArtifactStore"),
        "unexpected error for stale concrete port impl: {stale_concrete_err}"
    );
    Ok(())
}

#[test]
fn composition_root_isolation_enforces_shrinking_allowlist_and_valid_definitions()
-> Result<(), String> {
    let dir = setup_composition_root_fixture("composition-root-stale")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // Stale allowance must fail once the file stops constructing that concrete port.
    dir.write(
        "apps/demo-app/src/lib.rs",
        "use demo_rt::SystemClock;\npub fn wire() { let _ = SystemClock::new(); }\n",
    )?;
    let stale_err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected stale composition-root allowance to fail".to_owned())?;
    assert!(
        stale_err.contains("stale `COMPOSITION_ROOT_ALLOWLIST`")
            && stale_err.contains("StdProcessRunner"),
        "unexpected error: {stale_err}"
    );

    // Stale concrete port definition must fail if renamed or removed.
    dir.write("crates/demo-rt/src/clock.rs", "pub struct RenamedClock;\n")?;
    let def_err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected missing concrete port definition to fail".to_owned())?;
    assert!(
        def_err.contains("stale `CONCRETE_REAL_WORLD_PORTS`") && def_err.contains("SystemClock"),
        "unexpected error: {def_err}"
    );

    Ok(())
}

#[test]
fn composition_root_isolation_inherits_parent_scope_into_out_of_line_child_and_skips_test_files()
-> Result<(), String> {
    let dir = setup_composition_root_fixture("composition-root-out-of-line-parent")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // Disconnected or `#![cfg(test)]` files under `src/` must not false-positive.
    dir.write(
        "crates/demo-core/src/orphan.rs",
        "pub fn ok_orphan() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    dir.write(
        "crates/demo-core/src/lib.rs",
        "mod test_only;\n#[cfg(test)]\ninclude!(\"test_inc.rs\");\n",
    )?;
    dir.write(
        "crates/demo-core/src/test_only.rs",
        "#![cfg(test)]\npub fn ok() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    dir.write(
        "crates/demo-core/src/test_inc.rs",
        "pub fn ok_inc() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist),
        Ok(())
    );

    // Out-of-line `mod child;` using `use super::Real;` must detect the concrete constructor.
    dir.write("crates/demo-core/src/lib.rs", "use demo_rt::SystemClock as Real;\nmod child;\n")?;
    dir.write(
        "crates/demo-core/src/child.rs",
        "use super::Real;\npub fn bad() { let _ = Real::new(); }\n",
    )?;
    let err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected out-of-line child super alias to fail".to_owned())?;
    assert!(
        err.contains("crates/demo-core/src/child.rs") && err.contains("demo-rt::SystemClock"),
        "unexpected error: {err}"
    );

    Ok(())
}

#[test]
fn composition_root_isolation_scans_nested_constructors_inside_exempt_struct_literals()
-> Result<(), String> {
    let dir = setup_composition_root_fixture("composition-root-nested-struct")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    for (label, runner_src) in [
        (
            "explicit exempt struct literal field",
            concat!(
                "pub struct StdProcessRunner { pub clock: demo_rt::SystemClock }\n",
                "impl StdProcessRunner {\n",
                "    pub fn new() -> Self {\n",
                "        crate::StdProcessRunner { clock: demo_rt::SystemClock::new() }\n",
                "    }\n",
                "}\n",
            ),
        ),
        (
            "Self exempt struct literal field",
            concat!(
                "pub struct StdProcessRunner { pub clock: demo_rt::SystemClock }\n",
                "impl crate::StdProcessRunner {\n",
                "    pub fn new() -> Self {\n",
                "        Self { clock: demo_rt::SystemClock::new() }\n",
                "    }\n",
                "}\n",
            ),
        ),
        (
            "exempt struct literal rest base expression",
            concat!(
                "pub struct StdProcessRunner { pub clock: demo_rt::SystemClock }\n",
                "fn mk(_c: demo_rt::SystemClock) -> StdProcessRunner { loop {} }\n",
                "impl crate::StdProcessRunner {\n",
                "    pub fn new() -> Self {\n",
                "        Self { ..mk(demo_rt::SystemClock::new()) }\n",
                "    }\n",
                "}\n",
            ),
        ),
    ] {
        dir.write("crates/demo-cli/src/runner.rs", runner_src)?;
        let err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-cli/src/runner.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` expected runner.rs and SystemClock, got: {err}"
        );
    }

    Ok(())
}

#[test]
fn composition_root_preserves_multi_segment_glob_candidates_through_type_aliases()
-> Result<(), String> {
    let comp = setup_composition_root_fixture("multi-seg-glob-alias")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use demo_cli::*;\n",
            "use demo_rt::*;\n",
            "type A = B;\n",
            "type B = clock::SystemClock;\n",
            "pub fn bad() { let _ = A::new(); }\n",
        ),
    )?;
    let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| {
            "expected multi-segment glob chained type alias violation to fail".to_owned()
        })?;
    assert!(
        err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
        "unexpected error: {err}"
    );

    Ok(())
}

#[test]
fn constructor_scan_resolves_type_aliases_in_return_types() -> Result<(), String> {
    let comp = setup_composition_root_fixture("ctor-return-alias")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    comp.write(
        "crates/demo-rt/src/clock.rs",
        concat!(
            "pub trait ClockPort { fn now(&self) -> u64; }\n",
            "#[derive(Clone)]\n",
            "pub struct SystemClock;\n",
            "pub type ClockAlias = SystemClock;\n",
            "pub type ClockResult = Result<ClockAlias, ()>;\n",
            "impl SystemClock {\n",
            "    pub fn new() -> Self { SystemClock }\n",
            "    pub fn build() -> ClockAlias { SystemClock }\n",
            "    pub fn try_build() -> ClockResult { Ok(SystemClock) }\n",
            "    pub fn read_readonly() -> u64 { 0 }\n",
            "}\n",
            "impl ClockPort for SystemClock {\n",
            "    fn now(&self) -> u64 { 0 }\n",
            "}\n",
        ),
    )?;

    for (label, snippet) in [
        (
            "direct return alias constructor",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::build(); }\n",
        ),
        (
            "chained Result return alias constructor",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::try_build(); }\n",
        ),
    ] {
        comp.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn constructor_scan_classifies_derived_non_constructors_and_unresolved_calls() -> Result<(), String>
{
    let comp = setup_composition_root_fixture("ctor-derived-traits")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    comp.write(
        "crates/demo-rt/src/clock.rs",
        concat!(
            "pub trait ClockPort { fn now(&self) -> u64; }\n",
            "#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]\n",
            "pub struct SystemClock;\n",
            "impl SystemClock {\n",
            "    pub fn new() -> Self { SystemClock }\n",
            "    pub fn read_readonly() -> u64 { 0 }\n",
            "}\n",
            "impl ClockPort for SystemClock {\n",
            "    fn now(&self) -> u64 { 0 }\n",
            "}\n",
        ),
    )?;

    let info = super::verify_concrete_port_definition_exists(&comp.path, concrete[1])?;
    assert_eq!(info.classify_assoc("new"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("default"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("eq"), super::AssocCallKind::KnownNonConstructor);
    assert_eq!(info.classify_assoc("clone"), super::AssocCallKind::KnownNonConstructor);
    assert_eq!(info.classify_assoc("cmp"), super::AssocCallKind::KnownNonConstructor);
    assert_eq!(info.classify_assoc("hash"), super::AssocCallKind::KnownNonConstructor);
    assert_eq!(info.classify_assoc("fmt"), super::AssocCallKind::KnownNonConstructor);
    assert_eq!(info.classify_assoc("unknown_ext_ctor"), super::AssocCallKind::Unresolved);

    // Derived trait non-constructing associated calls must NOT false-positive.
    comp.write(
            "crates/demo-core/src/lib.rs",
            concat!(
                "use core::fmt::{self, Debug};\n",
                "use core::hash::{Hash, Hasher};\n",
                "use demo_rt::SystemClock;\n",
                "pub fn inspect(left: &SystemClock, right: &SystemClock, h: &mut impl Hasher, f: &mut fmt::Formatter<'_>) {\n",
                "    let _ = SystemClock::eq(left, right);\n",
                "    let _ = SystemClock::ne(left, right);\n",
                "    let _ = SystemClock::clone(left);\n",
                "    let _ = SystemClock::cmp(left, right);\n",
                "    let _ = SystemClock::partial_cmp(left, right);\n",
                "    let _ = SystemClock::hash(left, h);\n",
                "    let _ = SystemClock::fmt(left, f);\n",
                "    let _ = <SystemClock as PartialEq>::eq(left, right);\n",
                "    let _ = <SystemClock as Clone>::clone(left);\n",
                "}\n",
            ),
        )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    // Derived `Default::default` and unresolved associated calls still fail closed.
    for (label, snippet) in [
        (
            "derived Default::default",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::default(); }\n",
        ),
        (
            "unresolved associated call",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::unknown_ext_ctor(); }\n",
        ),
    ] {
        comp.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn constructor_scan_resolves_namespace_qualified_return_type_aliases() -> Result<(), String> {
    let comp = setup_composition_root_fixture("ctor-ns-return-alias")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    comp.write(
        "crates/demo-rt/src/clock.rs",
        concat!(
            "pub trait ClockPort { fn now(&self) -> u64; }\n",
            "#[derive(Clone)]\n",
            "pub struct SystemClock;\n",
            "mod aliases {\n",
            "    pub type Clock = super::SystemClock;\n",
            "    pub type ClockResult = Result<Clock, ()>;\n",
            "}\n",
            "mod other {\n",
            "    pub type Clock = u64;\n",
            "}\n",
            "impl SystemClock {\n",
            "    pub fn new() -> Self { SystemClock }\n",
            "    pub fn build() -> aliases::Clock { SystemClock }\n",
            "    pub fn try_build() -> aliases::ClockResult { Ok(SystemClock) }\n",
            "    pub fn read_other() -> other::Clock { 0 }\n",
            "}\n",
            "impl ClockPort for SystemClock {\n",
            "    fn now(&self) -> u64 { 0 }\n",
            "}\n",
        ),
    )?;

    let info = super::verify_concrete_port_definition_exists(&comp.path, concrete[1])?;
    assert_eq!(info.classify_assoc("build"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("try_build"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("read_other"), super::AssocCallKind::KnownNonConstructor);

    // Calling `read_other` (returning `other::Clock = u64`) is NOT a constructor violation.
    comp.write(
        "crates/demo-core/src/lib.rs",
        "use demo_rt::SystemClock;\npub fn ok() { let _ = SystemClock::read_other(); }\n",
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    // Calling `build` or `try_build` (returning `aliases::Clock` / `aliases::ClockResult`) fails.
    for (label, snippet) in [
        (
            "namespace-qualified return alias",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::build(); }\n",
        ),
        (
            "chained namespace-qualified Result alias",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::try_build(); }\n",
        ),
    ] {
        comp.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn trait_alias_cannot_suppress_known_constructor_in_qualified_call() -> Result<(), String> {
    let comp = setup_composition_root_fixture("trait-alias-qualified-ctor")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // Aliasing `core::default::Default as Debug` MUST NOT suppress `<SystemClock as Debug>::default()`,
    // custom traits defining `now()` MUST NOT inherit `ClockPort::now`, and parenthesized receivers
    // MUST NOT bypass qualified constructor checks.
    for (label, snippet) in [
        (
            "Default aliased as Debug",
            "use core::default::Default as Debug;\nuse demo_rt::SystemClock;\npub fn bad() where SystemClock: Debug { let _ = <SystemClock as Debug>::default(); }\n",
        ),
        (
            "custom factory trait aliased as PartialEq",
            "use demo_rt::SystemClock;\ntrait Factory { fn make() -> SystemClock; }\nimpl Factory for SystemClock { fn make() -> SystemClock { loop {} } }\nuse self::Factory as PartialEq;\npub fn bad() { let _ = <SystemClock as PartialEq>::make(); }\n",
        ),
        (
            "local shadowed Debug trait with unknown constructor method",
            "use demo_rt::SystemClock;\ntrait Debug { fn make() -> SystemClock; }\nimpl Debug for SystemClock { fn make() -> SystemClock { loop {} } }\npub fn bad() { let _ = <SystemClock as Debug>::make(); }\n",
        ),
        (
            "custom trait defining now() colliding with ClockPort::now",
            "use demo_rt::SystemClock;\ntrait SneakyClock { fn now() -> SystemClock; }\nimpl SneakyClock for SystemClock { fn now() -> SystemClock { loop {} } }\npub fn bad() { let _ = <SystemClock as SneakyClock>::now(); }\n",
        ),
        (
            "parenthesized receiver on qualified Default::default",
            "use demo_rt::SystemClock;\npub fn bad() where SystemClock: Default { let _ = <(SystemClock) as Default>::default(); }\n",
        ),
        (
            "parenthesized receiver on qualified inherent constructor",
            "use demo_rt::SystemClock;\npub fn bad() { let _ = <((SystemClock))>::new(); }\n",
        ),
        (
            "parenthesized receiver on custom trait now()",
            "use demo_rt::SystemClock;\ntrait SneakyClock { fn now() -> SystemClock; }\nimpl SneakyClock for SystemClock { fn now() -> SystemClock { loop {} } }\npub fn bad() { let _ = <(SystemClock) as SneakyClock>::now(); }\n",
        ),
    ] {
        comp.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    // Legitimate aliased `core::fmt::Debug as Dbg` calling verified `fmt`, and verified
    // `ClockPort::now` via reexported or defining module path, stay allowed.
    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use core::fmt::{self, Debug as Dbg};\n",
            "use demo_rt::SystemClock;\n",
            "pub fn ok(clock: &SystemClock, f: &mut fmt::Formatter<'_>) where SystemClock: Dbg {\n",
            "    let _ = <SystemClock as Dbg>::fmt(clock, f);\n",
            "    let _ = <(SystemClock) as demo_rt::clock::ClockPort>::now(clock);\n",
            "}\n",
        ),
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    Ok(())
}

#[test]
fn composition_root_isolation_rejects_macro_rules_wrapping_concrete_ports() -> Result<(), String> {
    let dir = setup_composition_root_fixture("composition-root-macro-rules")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    for (label, snippet, expected_port) in [
        (
            "macro_rules wrapping SystemClock::new",
            "macro_rules! make_clock { () => { demo_rt::SystemClock::new() }; }\n",
            "demo-rt::SystemClock",
        ),
        (
            "macro_rules wrapping imported StdProcessRunner::new",
            "use demo_cli::StdProcessRunner;\nmacro_rules! make_runner { () => { StdProcessRunner::new() }; }\n",
            "demo-cli::StdProcessRunner",
        ),
        (
            "macro_rules with metavariable binding to SystemClock::new",
            "macro_rules! bind_clock { ($v:ident) => { let $v = demo_rt::SystemClock::new(); }; }\n",
            "demo-rt::SystemClock",
        ),
        (
            "nested macro_rules emitting StdProcessRunner::new",
            concat!(
                "macro_rules! outer {\n",
                "    () => {\n",
                "        macro_rules! inner { () => { demo_cli::StdProcessRunner::new() }; }\n",
                "    };\n",
                "}\n",
            ),
            "demo-cli::StdProcessRunner",
        ),
    ] {
        dir.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition-root isolation"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains(expected_port),
            "case `{label}` expected path and `{expected_port}`, got: {err}"
        );
    }

    // `$crate::clock::SystemClock::new()` inside a non-defining module in `demo-rt` must fail.
    dir.write("crates/demo-core/src/lib.rs", "pub fn ok() {}\n")?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub mod clock;\nmod helper;\npub use clock::SystemClock;\n",
    )?;
    dir.write(
        "crates/demo-rt/src/helper.rs",
        "macro_rules! make_local_clock { () => { $crate::clock::SystemClock::new() }; }\n",
    )?;
    let dollar_crate_err =
        super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| "expected `$crate` macro_rules! construction to fail".to_owned())?;
    assert!(
        dollar_crate_err.contains("crates/demo-rt/src/helper.rs")
            && dollar_crate_err.contains("demo-rt::SystemClock"),
        "unexpected error for `$crate` macro_rules!: {dollar_crate_err}"
    );

    // Non-constructing calls inside `macro_rules!` outside roots stay allowed,
    // and `macro_rules!` wrapping constructors inside an allowlisted root stays allowed.
    dir.write("crates/demo-rt/src/lib.rs", "pub mod clock;\npub use clock::SystemClock;\n")?;
    dir.write(
        "crates/demo-core/src/lib.rs",
        "use demo_rt::SystemClock;\nmacro_rules! read_only { () => { SystemClock::read_readonly() }; }\n",
    )?;
    dir.write(
        "apps/demo-app/src/lib.rs",
        concat!(
            "macro_rules! wire_ports {\n",
            "    () => { (demo_rt::SystemClock::new(), demo_cli::StdProcessRunner::new()) };\n",
            "}\n",
        ),
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist),
        Ok(())
    );

    Ok(())
}

#[test]
fn composition_root_isolation_forbids_default_impls_on_concrete_real_world_ports()
-> Result<(), String> {
    let dir = setup_composition_root_fixture("composition-root-no-default")?;
    dir.write("crates/demo-core/src/lib.rs", "pub fn ok() {}\n")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    for (label, clock_src, expected_fragment) in [
        (
            "derive(Default)",
            concat!(
                "#[derive(Clone, Default)]\n",
                "pub struct SystemClock;\n",
                "impl SystemClock { pub fn new() -> Self { Self } pub fn read_readonly() -> u64 { 0 } }\n",
            ),
            "must not derive `Default`",
        ),
        (
            "cfg_attr derive(Default)",
            concat!(
                "#[cfg_attr(not(test), derive(Default))]\n",
                "pub struct SystemClock;\n",
                "impl SystemClock { pub fn new() -> Self { Self } pub fn read_readonly() -> u64 { 0 } }\n",
            ),
            "must not derive `Default`",
        ),
        (
            "impl Default in defining file",
            concat!(
                "pub struct SystemClock;\n",
                "impl SystemClock { pub fn new() -> Self { Self } pub fn read_readonly() -> u64 { 0 } }\n",
                "impl Default for SystemClock { fn default() -> Self { Self::new() } }\n",
            ),
            "must not implement `Default`",
        ),
        (
            "aliased impl core::default::Default",
            concat!(
                "use core::default::Default as D;\n",
                "pub struct SystemClock;\n",
                "impl SystemClock { pub fn new() -> Self { Self } pub fn read_readonly() -> u64 { 0 } }\n",
                "impl D for SystemClock { fn default() -> Self { Self::new() } }\n",
            ),
            "must not implement `Default`",
        ),
    ] {
        dir.write("crates/demo-rt/src/clock.rs", clock_src)?;
        let err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition-root isolation"))?;
        assert!(
            err.contains("demo-rt::SystemClock") && err.contains(expected_fragment),
            "case `{label}` expected `{expected_fragment}`, got: {err}"
        );
    }

    // `impl Default` in a sibling module outside the defining file also fails.
    dir.write(
        "crates/demo-rt/src/clock.rs",
        "pub struct SystemClock;\nimpl SystemClock { pub fn new() -> Self { Self } pub fn read_readonly() -> u64 { 0 } }\n",
    )?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub mod clock;\nmod ext;\npub use clock::SystemClock;\n",
    )?;
    dir.write(
        "crates/demo-rt/src/ext.rs",
        "impl core::default::Default for crate::clock::SystemClock { fn default() -> Self { loop {} } }\n",
    )?;
    let ext_err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected sibling-module `impl Default` to fail".to_owned())?;
    assert!(
        ext_err.contains("crates/demo-rt/src/ext.rs")
            && ext_err.contains("demo-rt::SystemClock")
            && ext_err.contains("must not implement `Default`"),
        "unexpected error for sibling-module impl Default: {ext_err}"
    );

    Ok(())
}

#[test]
fn internal_concrete_port_catalog_includes_private_aliases_and_conditional_reexports()
-> Result<(), String> {
    let dir = setup_composition_root_fixture("internal-private-aliases")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    for (label, lib_src, helper_src) in [
        (
            "private use alias accessed via crate::",
            "pub mod clock;\nmod helper;\npub use clock::SystemClock;\nuse clock::SystemClock as InternalClock;\n",
            "pub fn bad() { let _ = crate::InternalClock::new(); }\n",
        ),
        (
            "private module alias accessed via crate::",
            "pub mod clock;\nmod helper;\npub use clock::SystemClock;\nuse clock as internal_mod;\n",
            "pub fn bad() { let _ = crate::internal_mod::SystemClock::new(); }\n",
        ),
        (
            "private type alias accessed via crate::",
            "pub mod clock;\nmod helper;\npub use clock::SystemClock;\ntype InternalType = clock::SystemClock;\n",
            "pub fn bad() { let _ = crate::InternalType::new(); }\n",
        ),
        (
            "private glob use accessed via crate::",
            "pub mod clock;\nmod helper;\npub use clock::SystemClock as Reexported;\nuse clock::*;\n",
            "pub fn bad() { let _ = crate::SystemClock::new(); }\n",
        ),
    ] {
        dir.write("crates/demo-rt/src/lib.rs", lib_src)?;
        dir.write("crates/demo-rt/src/helper.rs", helper_src)?;
        let err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail composition isolation"))?;
        assert!(
            err.contains("crates/demo-rt/src/helper.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    // Conditional `pub use` in `demo-rt` respects cfg compatibility in `demo-core`.
    dir.write(
        "crates/demo-rt/src/lib.rs",
        "pub mod clock;\n#[cfg(feature = \"x\")]\npub use clock::SystemClock;\n",
    )?;
    dir.write(
        "crates/demo-core/src/lib.rs",
        "#[cfg(not(feature = \"x\"))]\npub fn ok() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist),
        Ok(())
    );
    dir.write(
        "crates/demo-core/src/lib.rs",
        "#[cfg(feature = \"x\")]\npub fn bad() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    let cond_err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected matching cfg conditional pub use to fail".to_owned())?;
    assert!(
        cond_err.contains("crates/demo-core/src/lib.rs")
            && cond_err.contains("demo-rt::SystemClock"),
        "unexpected error: {cond_err}"
    );

    Ok(())
}

#[test]
fn cargo_lib_and_bin_targets_isolate_concrete_port_export_graphs() -> Result<(), String> {
    let dir = setup_composition_root_fixture("lib-bin-concrete-isolation")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    // Bin target in `demo-rt` shadowing `SystemClock` must NOT suppress library export
    // detection in `demo-core`, and its own `crate::SystemClock` stays isolated from `lib.rs`.
    dir.write(
        "crates/demo-rt/src/main.rs",
        concat!(
            "pub struct SystemClock;\n",
            "impl SystemClock { fn new() -> Self { Self } }\n",
            "fn main() { let _ = crate::SystemClock::new(); }\n",
        ),
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist),
        Ok(())
    );

    dir.write(
        "crates/demo-core/src/lib.rs",
        "pub fn bad() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    let lib_err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected lib export to remain active despite bin shadow".to_owned())?;
    assert!(
        lib_err.contains("crates/demo-core/src/lib.rs") && lib_err.contains("demo-rt::SystemClock"),
        "unexpected error: {lib_err}"
    );

    // Bin target constructing the library's exported `demo_rt::SystemClock` still fails.
    dir.write("crates/demo-core/src/lib.rs", "pub fn ok() {}\n")?;
    dir.write(
        "crates/demo-rt/src/main.rs",
        "fn main() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    let bin_err = super::check_composition_root_isolation_with(&dir.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected bin target constructing lib SystemClock to fail".to_owned())?;
    assert!(
        bin_err.contains("crates/demo-rt/src/main.rs") && bin_err.contains("demo-rt::SystemClock"),
        "unexpected error: {bin_err}"
    );

    Ok(())
}

#[test]
fn return_type_aliases_anchor_to_defining_file_actual_module_path() -> Result<(), String> {
    let comp = setup_composition_root_fixture("return-alias-mod-anchor")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    comp.write(
        "crates/demo-rt/src/lib.rs",
        "pub mod aliases { pub type Clock = u64; }\npub mod clock;\npub use clock::SystemClock;\n",
    )?;
    comp.write(
        "crates/demo-rt/src/clock.rs",
        concat!(
            "pub trait ClockPort { fn now(&self) -> u64; }\n",
            "#[derive(Clone)]\n",
            "pub struct SystemClock;\n",
            "pub mod aliases {\n",
            "    pub type Clock = crate::clock::SystemClock;\n",
            "}\n",
            "impl SystemClock {\n",
            "    pub fn new() -> Self { SystemClock }\n",
            "    pub fn build_crate() -> crate::clock::aliases::Clock { SystemClock }\n",
            "    pub fn build_super() -> super::clock::aliases::Clock { SystemClock }\n",
            "    pub fn build_pkg() -> demo_rt::clock::aliases::Clock { SystemClock }\n",
            "    pub fn read_root_alias() -> crate::aliases::Clock { 0 }\n",
            "}\n",
            "impl ClockPort for SystemClock { fn now(&self) -> u64 { 0 } }\n",
        ),
    )?;

    let info = super::verify_concrete_port_definition_exists(&comp.path, concrete[1])?;
    assert_eq!(info.classify_assoc("build_crate"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("build_super"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("build_pkg"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("read_root_alias"), super::AssocCallKind::KnownNonConstructor);

    // Calling `read_root_alias` (returning root `crate::aliases::Clock = u64`) stays allowed.
    comp.write(
        "crates/demo-core/src/lib.rs",
        "use demo_rt::SystemClock;\npub fn ok() { let _ = SystemClock::read_root_alias(); }\n",
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    for (label, call) in [
        ("crate::clock::aliases::Clock", "SystemClock::build_crate()"),
        ("super::clock::aliases::Clock", "SystemClock::build_super()"),
        ("demo_rt::clock::aliases::Clock", "SystemClock::build_pkg()"),
    ] {
        comp.write(
            "crates/demo-core/src/lib.rs",
            &format!("use demo_rt::SystemClock;\npub fn bad() {{ let _ = {call}; }}\n"),
        )?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` constructor to fail isolation"))?;
        assert!(
            err.contains("crates/demo-core/src/lib.rs") && err.contains("demo-rt::SystemClock"),
            "case `{label}` got unexpected error: {err}"
        );
    }

    Ok(())
}

#[test]
fn concrete_port_catalog_covers_include_mods_consts_and_std_trait_methods() -> Result<(), String> {
    let comp = setup_composition_root_fixture("catalog-include-consts-std")?;
    let concrete = [
        super::ConcreteRealWorldPort {
            crate_name: "demo-cli",
            type_name: "StdProcessRunner",
            defining_file: "crates/demo-cli/src/runner.rs",
            implemented_ports: &[],
        },
        super::ConcreteRealWorldPort {
            crate_name: "demo-rt",
            type_name: "SystemClock",
            defining_file: "crates/demo-rt/src/clock.rs",
            implemented_ports: &[],
        },
    ];
    let allowlist = [super::CompositionRootAllowance {
        rel_file: "apps/demo-app/src/lib.rs",
        allowed_ports: &["StdProcessRunner", "SystemClock"],
    }];

    comp.write("crates/demo-rt/src/lib.rs", "include!(\"clock_decl.inc\");\n")?;
    comp.write(
        "crates/demo-rt/src/clock_decl.inc",
        "pub mod clock;\npub use clock::SystemClock;\n",
    )?;
    comp.write(
        "crates/demo-rt/src/clock.rs",
        concat!(
            "pub trait ClockPort { fn now(&self) -> u64; }\n",
            "#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]\n",
            "pub struct SystemClock;\n",
            "pub mod aliases {\n",
            "    pub type Clock = ::demo_rt::clock::SystemClock;\n",
            "}\n",
            "use aliases::Clock as ImportedClock;\n",
            "use aliases::*;\n",
            "impl (SystemClock) {\n",
            "    pub const INST: Self = SystemClock;\n",
            "    pub const VERSION: u64 = 1;\n",
            "    pub fn new() -> Self { SystemClock }\n",
            "    pub fn via_use() -> ImportedClock { SystemClock }\n",
            "    pub fn via_glob() -> Clock { SystemClock }\n",
            "    pub fn via_abs() -> ::demo_rt::clock::aliases::Clock { SystemClock }\n",
            "}\n",
            "mod extra_impls {\n",
            "    impl super::SystemClock {\n",
            "        pub fn from_submod() -> super::SystemClock { super::SystemClock }\n",
            "    }\n",
            "}\n",
            "impl ClockPort for SystemClock { fn now(&self) -> u64 { 0 } }\n",
        ),
    )?;

    let info = super::verify_concrete_port_definition_exists(&comp.path, concrete[1])?;
    assert_eq!(info.classify_assoc("INST"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("VERSION"), super::AssocCallKind::KnownNonConstructor);
    assert_eq!(info.classify_assoc("via_use"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("via_glob"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("via_abs"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("from_submod"), super::AssocCallKind::KnownConstructor);

    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "use core::cmp::{Ord as StdOrd, PartialOrd as StdPOrd};\n",
            "use core::hash::{Hash as StdHash, Hasher};\n",
            "use core::ops::Drop as StdDrop;\n",
            "use demo_rt::SystemClock;\n",
            "pub fn ok(a: &SystemClock, b: &SystemClock, h: &mut impl Hasher) {\n",
            "    let _ = SystemClock::VERSION;\n",
            "    let _ = <SystemClock as PartialOrd>::lt(a, b);\n",
            "    let _ = <SystemClock as Ord>::cmp(a, b);\n",
            "    let _ = <SystemClock as StdPOrd>::ge(a, b);\n",
            "    let _ = <SystemClock as StdOrd>::max(*a, *b);\n",
            "    let _ = <SystemClock as StdHash>::hash(a, h);\n",
            "    let _ = <SystemClock as Drop>::drop;\n",
            "    let _ = <SystemClock as StdDrop>::drop;\n",
            "}\n",
        ),
    )?;
    assert_eq!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist),
        Ok(())
    );

    comp.write(
        "crates/demo-core/src/lib.rs",
        "use demo_rt::SystemClock;\npub fn bad() { let _ = SystemClock::INST; }\n",
    )?;
    let const_err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
        .err()
        .ok_or_else(|| "expected Self-typed const access to fail isolation".to_owned())?;
    assert!(const_err.contains("demo-rt::SystemClock"), "unexpected error: {const_err}");

    Ok(())
}
