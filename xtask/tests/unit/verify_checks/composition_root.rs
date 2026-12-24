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

#[test]
fn composition_root_mod_validates_manifest_allowlist_and_io_errors() -> Result<(), String> {
    // Wrapper `check_composition_root_isolation` fails on empty dir.
    let empty = TempDir::new("comp-root-wrapper-empty")?;
    assert!(super::check_composition_root_isolation(&empty.path).is_err());

    let dir = setup_port_classification_fixture("comp-root-mod-validation")?;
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
        rationale: "in-memory store",
    }];

    // Duplicate CONCRETE_REAL_WORLD_PORTS entry.
    let dup_concrete = [concrete[0], concrete[0]];
    assert!(
        super::check_composition_root_isolation_with_classification(
            &dir.path,
            &dup_concrete,
            &[],
            &port_manifest,
            &exempt,
        )
        .err()
        .is_some_and(|e| e.contains("duplicate `CONCRETE_REAL_WORLD_PORTS`"))
    );

    // Unknown implemented_ports trait on concrete port.
    let unknown_port_trait =
        [super::ConcreteRealWorldPort { implemented_ports: &["NonExistentPort"], ..concrete[0] }];
    assert!(
        super::check_composition_root_isolation_with_classification(
            &dir.path,
            &unknown_port_trait,
            &[],
            &port_manifest,
            &exempt,
        )
        .err()
        .is_some_and(|e| e.contains("unknown port trait `NonExistentPort`"))
    );

    // Duplicate implemented_ports entry on concrete port.
    let dup_impl_ports = [super::ConcreteRealWorldPort {
        implemented_ports: &["ArtifactStore", "ArtifactStore"],
        ..concrete[0]
    }];
    assert!(
        super::check_composition_root_isolation_with_classification(
            &dir.path,
            &dup_impl_ports,
            &[],
            &port_manifest,
            &exempt,
        )
        .err()
        .is_some_and(|e| e.contains("duplicate `implemented_ports` entry"))
    );

    // Empty rationale on EXEMPT_PORT_IMPLEMENTATIONS.
    let empty_rationale = [super::ExemptPortImplementation { rationale: "   ", ..exempt[0] }];
    assert!(
        super::check_composition_root_isolation_with_classification(
            &dir.path,
            &concrete,
            &[],
            &port_manifest,
            &empty_rationale,
        )
        .err()
        .is_some_and(|e| e.contains("empty rationale"))
    );

    // Unknown port_trait on EXEMPT_PORT_IMPLEMENTATIONS.
    let unknown_exempt_trait =
        [super::ExemptPortImplementation { port_trait: "GhostPort", ..exempt[0] }];
    assert!(
        super::check_composition_root_isolation_with_classification(
            &dir.path,
            &concrete,
            &[],
            &port_manifest,
            &unknown_exempt_trait,
        )
        .err()
        .is_some_and(|e| e.contains("unknown port trait `GhostPort`"))
    );

    // Non-empty exempt_impls with empty port_manifest (known_port_traits empty branch).
    assert_eq!(
        super::check_composition_root_isolation_with_classification(
            &dir.path,
            &concrete,
            &[],
            &[],
            &exempt,
        ),
        Ok(())
    );

    Ok(())
}

#[test]
fn composition_root_mod_validates_allowlist_duplicates_and_io_errors() -> Result<(), String> {
    let dir = setup_port_classification_fixture("comp-root-mod-io-validation")?;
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
        rationale: "in-memory store",
    }];

    // Duplicate EXEMPT_PORT_IMPLEMENTATIONS entry.
    let dup_exempt = [exempt[0], exempt[0]];
    assert!(
        super::check_composition_root_isolation_with_classification(
            &dir.path,
            &concrete,
            &[],
            &port_manifest,
            &dup_exempt,
        )
        .err()
        .is_some_and(|e| e.contains("duplicate `EXEMPT_PORT_IMPLEMENTATIONS`"))
    );

    // Unknown concrete port in COMPOSITION_ROOT_ALLOWLIST.
    let unknown_allow = [super::CompositionRootAllowance {
        rel_file: "crates/demo-consumer/src/lib.rs",
        allowed_ports: &["GhostPort"],
    }];
    assert!(
        super::check_composition_root_isolation_with_classification(
            &dir.path,
            &concrete,
            &unknown_allow,
            &port_manifest,
            &exempt,
        )
        .err()
        .is_some_and(|e| e.contains("unknown concrete port `GhostPort`"))
    );

    // Duplicate COMPOSITION_ROOT_ALLOWLIST entry.
    let dup_allow = [super::CompositionRootAllowance {
        rel_file: "crates/demo-consumer/src/lib.rs",
        allowed_ports: &["FileArtifactStore", "FileArtifactStore"],
    }];
    assert!(
        super::check_composition_root_isolation_with_classification(
            &dir.path,
            &concrete,
            &dup_allow,
            &port_manifest,
            &exempt,
        )
        .err()
        .is_some_and(|e| e.contains("duplicate `COMPOSITION_ROOT_ALLOWLIST`"))
    );

    Ok(())
}

#[test]
fn composition_root_mod_propagates_catalog_and_directory_io_errors() -> Result<(), String> {
    let dir = setup_port_classification_fixture("comp-root-mod-catalog-io")?;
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
        rationale: "in-memory store",
    }];

    // Consumer crate with unreadable `src/bin` triggers `collect_crate_entry_files?` at scan loop.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        dir.write("crates/demo-consumer/src/bin/tool.rs", "fn main() {}\n")?;
        let bin_dir = dir.path.join("crates/demo-consumer/src/bin");
        fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o000))
            .map_err(|err| format!("chmod 000 bin failed: {err}"))?;
        let res = super::check_composition_root_isolation_with_classification(
            &dir.path,
            &concrete,
            &[],
            &port_manifest,
            &exempt,
        );
        fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o755))
            .map_err(|err| format!("chmod 755 bin failed: {err}"))?;
        assert!(res.is_err());
    }

    // Malformed lib.rs in runtime triggers `build_concrete_port_catalog?`.
    dir.write("crates/symbiote-runtime/src/lib.rs", "fn broken( {")?;
    assert!(
        super::check_composition_root_isolation_with_classification(
            &dir.path,
            &concrete,
            &[],
            &port_manifest,
            &exempt,
        )
        .is_err()
    );

    // Malformed lib.rs in trait crate with empty concrete list triggers `build_port_trait_catalog?`.
    assert!(
        super::check_composition_root_isolation_with_classification(
            &dir.path,
            &[],
            &[],
            &port_manifest,
            &[],
        )
        .is_err()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let crates_dir = dir.path.join("crates");
        fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o000))
            .map_err(|err| format!("chmod 000 failed: {err}"))?;
        let res = super::check_composition_root_isolation_with_classification(
            &dir.path,
            &[],
            &[],
            &[],
            &[],
        );
        fs::set_permissions(&crates_dir, fs::Permissions::from_mode(0o755))
            .map_err(|err| format!("chmod 755 failed: {err}"))?;
        assert!(res.is_err());
    }

    Ok(())
}

#[test]
fn concrete_port_catalog_covers_enums_aliases_cycles_errors_and_fallbacks() -> Result<(), String> {
    let dir = TempDir::new("catalog-deep-edges")?;

    // 1. Missing defining file & unparseable defining file.
    let missing_entry = super::ConcreteRealWorldPort {
        crate_name: "demo-rt",
        type_name: "SystemClock",
        defining_file: "crates/demo-rt/src/missing.rs",
        implemented_ports: &[],
    };
    assert!(
        super::verify_concrete_port_definition_exists(&dir.path, missing_entry)
            .err()
            .is_some_and(|e| e.contains("unreadable"))
    );

    dir.write("crates/demo-rt/src/broken.rs", "fn bad( {")?;
    let broken_entry = super::ConcreteRealWorldPort {
        defining_file: "crates/demo-rt/src/broken.rs",
        ..missing_entry
    };
    assert!(
        super::verify_concrete_port_definition_exists(&dir.path, broken_entry)
            .err()
            .is_some_and(|e| e.contains("failed to parse"))
    );

    // 2. Standalone defining file with no Cargo.toml up to repo_root -> `pkg_dir == None` fallback.
    // Also tests enum concrete port, inline mod definition, #[cfg(test)] skipped, non-list attrs,
    // malformed derive, unsat cfg_attr derive, inherent `from(&self)` overriding std ctor,
    // trait impl const non-constructor, `type Assoc`, `impl MyAlias`, `impl ()`, `self::`,
    // `::other::Path`, `super::super::TooFar`, `use ::*;`, tuple `(SystemClock, Other)` early-stop.
    dir.write(
        "standalone/clock.rs",
        concat!(
            "#[cfg(test)] pub struct SystemClock;\n",
            "#[cfg(test)] type IgnoredAlias = SystemClock;\n",
            "pub trait ClockPort { const VER: u8; fn now(&self) -> u64; }\n",
            "pub mod holder {\n",
            "    use ::*;\n",
            "    use super::ClockPort;\n",
            "    #[doc = \"doc attr\"]\n",
            "    #[derive(Clone)]\n",
            "    #[derive(123)]\n",
            "    #[cfg_attr(false, derive(Default))]\n",
            "    #[cfg_attr(123, derive(Default))]\n",
            "    pub enum SystemClock { Live }\n",
            "    pub type AliasClock = self::SystemClock;\n",
            "    pub type OtherExt = ::other_crate::Thing;\n",
            "    pub type TooFar = super::super::super::Ghost;\n",
            "    pub type PairT = (SystemClock, u8);\n",
            "    pub struct Unrelated;\n",
            "    impl Unrelated {}\n",
            "    impl () {}\n",
            "    impl AliasClock {\n",
            "        pub fn from(&self) -> u64 { 0 }\n",
            "        pub fn make_pair() -> PairT { (SystemClock::Live, 0) }\n",
            "        #[cfg(test)] pub fn ignored_fn() {}\n",
            "        #[cfg(test)] pub const IGN_C: u8 = 0;\n",
            "        type Assoc = u8;\n",
            "    }\n",
            "    impl ClockPort for SystemClock {\n",
            "        const VER: u8 = 1;\n",
            "        fn now(&self) -> u64 { 0 }\n",
            "    }\n",
            "    mod out_of_line_decl;\n",
            "}\n",
        ),
    )?;
    let standalone_entry = super::ConcreteRealWorldPort {
        crate_name: "demo-rt",
        type_name: "SystemClock",
        defining_file: "standalone/clock.rs",
        implemented_ports: &[],
    };
    let info = super::verify_concrete_port_definition_exists(&dir.path, standalone_entry)?;
    assert_eq!(info.classify_assoc("from"), super::AssocCallKind::KnownNonConstructor);
    assert_eq!(info.classify_assoc("make_pair"), super::AssocCallKind::KnownConstructor);
    assert_eq!(info.classify_assoc("VER"), super::AssocCallKind::KnownNonConstructor);

    // 3. Orphan defining file inside a Cargo package (not reachable from lib.rs) -> `mod_paths.is_empty()` fallback.
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub fn ok() {}\n")?;
    dir.write("crates/demo-rt/src/orphan.rs", "pub struct OrphanClock;\n")?;
    let orphan_entry = super::ConcreteRealWorldPort {
        crate_name: "demo-rt",
        type_name: "OrphanClock",
        defining_file: "crates/demo-rt/src/orphan.rs",
        implemented_ports: &[],
    };
    assert!(super::verify_concrete_port_definition_exists(&dir.path, orphan_entry).is_ok());

    Ok(())
}

#[test]
fn concrete_port_catalog_covers_cycles_bin_targets_and_export_errors() -> Result<(), String> {
    let dir = TempDir::new("catalog-cycles-and-errors")?;

    // Cycles, `#![cfg(test)]`, `#[cfg(test)]`, duplicate cfg struct, and bin-only concrete port
    // in `collect_concrete_port_exports_in_file` & `collect_file_mod_paths_in_file`.
    dir.write(
        "crates/demo-rt/Cargo.toml",
        "[package]\nname = \"demo-rt\"\nautolib = false\n[[bin]]\nname = \"demo-rt\"\npath = \"src/main.rs\"\n",
    )?;
    dir.write(
        "crates/demo-rt/src/main.rs",
        concat!(
            "#[cfg(test)] mod test_only_item;\n",
            "mod cfg_test_file;\n",
            "#[path = \"main.rs\"] mod self_cycle;\n",
            "mod inner { include!(\"clock.rs\"); }\n",
            "fn main() {}\n",
        ),
    )?;
    dir.write("crates/demo-rt/src/cfg_test_file.rs", "#![cfg(test)]\npub struct Ign;\n")?;
    dir.write(
        "crates/demo-rt/src/clock.rs",
        concat!(
            "#[cfg(feature = \"a\")] pub struct SystemClock;\n",
            "#[cfg(feature = \"b\")] pub struct SystemClock;\n",
            "impl SystemClock { pub fn new() -> Self { loop {} } }\n",
        ),
    )?;
    let bin_entry = super::ConcreteRealWorldPort {
        crate_name: "demo-rt",
        type_name: "SystemClock",
        defining_file: "crates/demo-rt/src/clock.rs",
        implemented_ports: &[],
    };
    assert_eq!(super::check_composition_root_isolation_with(&dir.path, &[bin_entry], &[]), Ok(()));

    // 5. Read error, parse error, bad #[path], and missing include! in `collect_file_mod_paths_in_file`.
    dir.write("crates/demo-rt/src/main.rs", "mod bad_utf8;\nfn main() {}\n")?;
    dir.write_bytes("crates/demo-rt/src/bad_utf8.rs", &[0xff])?;
    assert!(super::verify_concrete_port_definition_exists(&dir.path, bin_entry).is_err());

    dir.write("crates/demo-rt/src/main.rs", "mod bad_syn;\nfn main() {}\n")?;
    dir.write("crates/demo-rt/src/bad_syn.rs", "fn broken( {")?;
    assert!(super::verify_concrete_port_definition_exists(&dir.path, bin_entry).is_err());

    dir.write("crates/demo-rt/src/main.rs", "#[path = 123] mod bad_p;\nfn main() {}\n")?;
    assert!(super::verify_concrete_port_definition_exists(&dir.path, bin_entry).is_err());

    dir.write("crates/demo-rt/src/main.rs", "#[path = 123] mod bad_in {}\nfn main() {}\n")?;
    assert!(super::verify_concrete_port_definition_exists(&dir.path, bin_entry).is_err());

    dir.write("crates/demo-rt/src/main.rs", "include!(\"missing.inc\");\nfn main() {}\n")?;
    assert!(super::verify_concrete_port_definition_exists(&dir.path, bin_entry).is_err());

    // 6. Same error paths in `collect_concrete_port_exports_in_file` via `check_composition_root_isolation_with`
    // (using standalone defining file so `verify_concrete_port_definition_exists` succeeds first).
    let comp = setup_composition_root_fixture("catalog-export-errors")?;
    let concrete = [super::ConcreteRealWorldPort {
        crate_name: "demo-rt",
        type_name: "SystemClock",
        defining_file: "standalone/clock.rs",
        implemented_ports: &[],
    }];
    comp.write("standalone/clock.rs", "pub struct SystemClock;\n")?;
    for (label, lib_src, extra) in [
        ("bad utf8 mod", "mod sub;\n", Some(("crates/demo-rt/src/sub.rs", &[0xffu8][..]))),
        (
            "bad syntax mod",
            "mod sub;\n",
            Some(("crates/demo-rt/src/sub.rs", b"fn broken( {".as_slice())),
        ),
        ("bad inline path", "#[path = 123] mod sub {}\n", None),
        ("bad out-of-line path", "#[path = 123] mod sub;\n", None),
        ("missing include", "include!(\"missing.inc\");\n", None),
    ] {
        comp.write("crates/demo-rt/src/lib.rs", lib_src)?;
        if let Some((path, bytes)) = extra {
            comp.write_bytes(path, bytes)?;
        }
        assert!(
            super::check_composition_root_isolation_with(&comp.path, &concrete, &[]).is_err(),
            "expected `{label}` error"
        );
    }

    Ok(())
}

#[test]
fn composition_root_scanner_covers_all_ast_items_exprs_macros_and_non_path_impls()
-> Result<(), String> {
    let comp = setup_composition_root_fixture("scanner-deep-edges")?;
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

    // 1. Clean expressions covering all `expr_attrs` variants, `#[cfg(test)]` attrs on
    // locals/fields/arms/macros/impl-items/trait-items, `stringify!`, `Self::read_readonly()`,
    // `core::cmp::PartialEq::eq`, `core::clone::Clone::clone`, `::core::fmt::Debug::fmt`,
    // non-matching struct literal, cycle guard, and `#![cfg(test)]` include.
    comp.write(
        "crates/demo-rt/src/clock.rs",
        concat!(
            "pub trait ClockPort { fn now(&self) -> u64; }\n",
            "#[derive(Debug, Clone, PartialEq)]\n",
            "pub struct SystemClock;\n",
            "impl SystemClock {\n",
            "    pub fn new() -> Self { Self }\n",
            "    pub fn read_readonly() -> u64 { 0 }\n",
            "}\n",
            "impl ClockPort for SystemClock { fn now(&self) -> u64 { 0 } }\n",
        ),
    )?;
    comp.write(
        "crates/demo-rt/src/lib.rs",
        "pub mod clock;\nmod ext;\npub use clock::SystemClock;\n",
    )?;
    comp.write(
        "crates/demo-rt/src/ext.rs",
        "impl crate::clock::SystemClock { pub fn ok_self_non_ctor() -> u64 { Self::read_readonly() } }\n",
    )?;
    comp.write(
        "crates/demo-core/src/cfg_test_inc.rs",
        "#![cfg(test)]\npub fn ignored() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    comp.write("crates/demo-core/src/cycle_inc.rs", "include!(\"cycle_inc.rs\");\n")?;
    comp.write(
        "crates/demo-core/src/lib.rs",
        concat!(
            "#[path = \"lib.rs\"] mod self_cycle;\n",
            "include!(\"cfg_test_inc.rs\");\n",
            "include!(\"cycle_inc.rs\");\n",
            "stringify!(demo_rt::SystemClock::new());\n",
            "const OK_C: u64 = 1;\nstatic OK_S: u64 = 2;\nstruct S { a: u8, b: u8 }\n",
            "trait Tr {\n",
            "    type Assoc;\n",
            "    #[cfg(test)] fn t_ig() { let _ = demo_rt::SystemClock::new(); }\n",
            "    #[cfg(test)] const C_IG: u8 = 0;\n",
            "    #[cfg(test)] my_mac!(demo_rt::SystemClock::new());\n",
            "    fn def_ok() { let _ = 1; }\n    const DEF_C: u8 = 1;\n    my_mac!(1 + 2);\n",
            "}\n",
            "impl S {\n",
            "    type T = u8;\n",
            "    #[cfg(test)] fn ig() { let _ = demo_rt::SystemClock::new(); }\n",
            "    #[cfg(test)] const IC: u8 = 0;\n",
            "    #[cfg(test)] my_mac!(demo_rt::SystemClock::new());\n",
            "    my_mac!(1, 2);\n",
            "}\n",
            "pub fn all_exprs(mut x: u8, o: Option<u8>, a: [u8; 2], f: impl core::future::Future<Output = ()>, clk: &demo_rt::SystemClock, fmt: &mut core::fmt::Formatter<'_>) {\n",
            "    #[cfg(test)] let _ignored = demo_rt::SystemClock::new();\n",
            "    let _uninit: u8;\n    let Some(_v) = o else { return; };\n",
            "    #[cfg(test)] my_stmt_mac!(demo_rt::SystemClock::new());\n",
            "    my_stmt_mac!(1 + 2);\n    let _ = [1, 2];\n    x = 2;\n",
            "    let _ = async { f.await };\n    let _ = x + 1;\n",
            "    loop { if x == 0 { continue; } else { break; } }\n",
            "    let _ = x as u16;\n    let _ = || 1;\n    let _ = const { 1 };\n",
            "    let s = S { #[cfg(test)] a: 1, a: 1, b: 2 };\n    let _ = s.a;\n",
            "    for _ in 0..1 {}\n    let _ = a[0];\n    if let Some(_) = o {}\n",
            "    match o { #[cfg(test)] Some(_) => {}, _ => {} }\n    let _ = o.is_some();\n",
            "    let _ = (1);\n    let _ = &x;\n    let _ = [0; 2];\n",
            "    let _ = try { o? };\n    let _ = (1, 2);\n    let _ = !true;\n",
            "    let _ = unsafe { 1 };\n    while false { yield 1; }\n",
            "    let _ = <demo_rt::SystemClock as core::cmp::PartialEq>::eq(clk, clk);\n",
            "    let _ = <demo_rt::SystemClock as core::clone::Clone>::clone(clk);\n",
            "    let _ = <demo_rt::SystemClock as ::core::fmt::Debug>::fmt(clk, fmt);\n",
            "    dsl!(a => b; c != d, e == f, g += h, , tail_item);\n",
            "    repeat_extra!(1; 2 extra);\n",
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
fn composition_root_scanner_covers_violations_short_circuits_and_io_errors() -> Result<(), String> {
    let comp = setup_composition_root_fixture("scanner-violation-edges")?;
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
        "pub mod clock;\nmod ext;\npub use clock::SystemClock;\n",
    )?;

    // 2. Violations across const, static, trait default fn/const/macro, impl macro,
    // `let ... else` diverge, stmt macro, `Self::new()`, struct literal, unresolved prelude trait,
    // double violation (short-circuit), macro containing `#![allow(..)]` File, DSL `=>` / `=` / Group,
    // and included file violation.
    comp.write(
        "crates/demo-rt/src/ext.rs",
        "impl crate::clock::SystemClock { pub fn bad_self_ctor() -> Self { Self::new() } }\n",
    )?;
    assert!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .is_some_and(|e| e.contains("crates/demo-rt/src/ext.rs"))
    );
    comp.write("crates/demo-rt/src/ext.rs", "pub fn clean() {}\n")?;

    comp.write(
        "crates/demo-core/src/inc_bad.rs",
        "pub fn from_inc() { let _ = demo_rt::SystemClock::new(); }\n",
    )?;
    for (label, snippet) in [
        ("const item", "const BAD: () = { let _ = demo_rt::SystemClock::new(); };\n"),
        ("static item", "static BAD: () = { let _ = demo_rt::SystemClock::new(); };\n"),
        ("impl macro", "struct X;\nimpl X { my_mac!(demo_rt::SystemClock::new()); }\n"),
        ("trait default fn", "trait T { fn f() { let _ = demo_rt::SystemClock::new(); } }\n"),
        (
            "trait default const",
            "trait T { const C: () = { let _ = demo_rt::SystemClock::new(); }; }\n",
        ),
        ("trait macro", "trait T { my_mac!(demo_rt::SystemClock::new()); }\n"),
        (
            "let-else diverge",
            "pub fn f(o: Option<u8>) { let Some(_) = o else { let _ = demo_rt::SystemClock::new(); return; }; }\n",
        ),
        ("stmt macro", "pub fn f() { my_stmt_mac!(demo_rt::SystemClock::new()); }\n"),
        ("struct literal outside root", "pub fn f() { let _ = demo_rt::SystemClock {}; }\n"),
        (
            "unresolved single-seg trait",
            "pub fn f() { let _ = <demo_rt::SystemClock as UnknownPrelude>::make(); }\n",
        ),
        (
            "multiple violations hit short-circuit guards",
            "pub fn f() { let _ = (demo_rt::SystemClock::new(), { 1 }, S { a: 1 }, my_mac!(1), demo_rt::SystemClock::new()); }\n",
        ),
        (
            "impl short-circuit after first method",
            "struct S;\nimpl S { fn a() { let _ = demo_rt::SystemClock::new(); } fn b() {} }\n",
        ),
        (
            "trait short-circuit after first method",
            "trait T { const NO_DEF: u8; fn a() { let _ = demo_rt::SystemClock::new(); } fn b() {} }\n",
        ),
        (
            "match arm short-circuit",
            "pub fn f(o: Option<u8>) { match o { Some(_) => { let _ = demo_rt::SystemClock::new(); } None => {} } }\n",
        ),
        (
            "field value short-circuit",
            "struct S { a: u8, b: u8 }\npub fn f() { let _ = S { a: demo_rt::SystemClock::new(), b: 1 }; }\n",
        ),
        (
            "macro with inner attr parses as syn::File",
            "my_file_mac!(#![allow(dead_code)] pub fn f() { let _ = demo_rt::SystemClock::new(); });\n",
        ),
        (
            "dsl fat arrow, joint eq, and group fallback",
            concat!(
                "pub fn f() {\n",
                "    let _ = <() as Clone>::clone;\n",
                "    let _ = <<u8 as Clone>::Output as Clone>::clone;\n",
                "    dsl!(let $x != $y; let $a == $b; let $c += $d; = $r; $l =; @ { demo_rt::SystemClock::new() }, @ { 1 });\n",
                "}\n",
            ),
        ),
        ("included file violation", "include!(\"inc_bad.rs\");\n"),
    ] {
        comp.write("crates/demo-core/src/lib.rs", snippet)?;
        let err = super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist)
            .err()
            .ok_or_else(|| format!("expected `{label}` to fail isolation"))?;
        assert!(err.contains("demo-rt::SystemClock"), "case `{label}` got: {err}");
    }

    Ok(())
}

#[test]
fn composition_root_scanner_propagates_mod_and_include_io_and_parse_errors() -> Result<(), String> {
    let comp = setup_composition_root_fixture("scanner-io-parse-errors")?;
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

    // Scanner IO/parse errors for out-of-line mod and included file.
    comp.write("crates/demo-core/src/lib.rs", "mod bad_utf8;\n")?;
    comp.write_bytes("crates/demo-core/src/bad_utf8.rs", &[0xff])?;
    assert!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist).is_err()
    );

    comp.write("crates/demo-core/src/lib.rs", "mod bad_syn;\n")?;
    comp.write("crates/demo-core/src/bad_syn.rs", "fn broken( {")?;
    assert!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist).is_err()
    );

    comp.write("crates/demo-core/src/lib.rs", "include!(\"bad_utf8.rs\");\n")?;
    assert!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist).is_err()
    );

    comp.write("crates/demo-core/src/lib.rs", "include!(\"bad_syn.rs\");\n")?;
    assert!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist).is_err()
    );

    // Expr-level `include!` reaches `scan_macro_for_concrete_ports` directly (bypassing item absorption).
    comp.write(
        "crates/demo-core/src/lib.rs",
        "pub fn f() { let _ = include!(\"bad_utf8.rs\"); }\n",
    )?;
    assert!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist).is_err()
    );

    comp.write(
        "crates/demo-core/src/lib.rs",
        "pub fn f() { let _ = include!(\"bad_syn.rs\"); }\n",
    )?;
    assert!(
        super::check_composition_root_isolation_with(&comp.path, &concrete, &allowlist).is_err()
    );

    Ok(())
}

#[test]
fn composition_root_scanner_formats_non_path_impl_self_types() -> Result<(), String> {
    // Non-path `impl ArtifactStore for <Ty>` formatting variants (`()`, `(u8, u8)`, `[u8]`,
    // `[u8; 2]`, `dyn Send`, `*const u8`, `fn()`, and `(InMemoryArtifactStore)`).
    let cls = setup_port_classification_fixture("scanner-non-path-impls")?;
    let port_manifest = [super::PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "ArtifactStore",
        kind: super::PublicTraitKind::Port,
    }];
    let cls_concrete = [super::ConcreteRealWorldPort {
        crate_name: "symbiote-runtime",
        type_name: "FileArtifactStore",
        defining_file: "crates/symbiote-runtime/src/file_store/artifact.rs",
        implemented_ports: &["ArtifactStore"],
    }];
    let cls_exempt = [super::ExemptPortImplementation {
        crate_name: "symbiote-runtime",
        type_name: "InMemoryArtifactStore",
        port_trait: "ArtifactStore",
        rationale: "in-memory store",
    }];
    for (self_ty, expected_name) in [
        ("()", "()"),
        ("(u8, u8)", "(...)"),
        ("[u8]", "[_]"),
        ("[u8; 2]", "[_; _]"),
        ("dyn Send", "dyn _"),
        ("*const u8", "*_"),
        ("fn()", "<non-path>"),
        ("(MyWrapped)", "MyWrapped"),
    ] {
        cls.write(
            "crates/demo-consumer/src/lib.rs",
            &format!(
                "use symbiote_runtime::ArtifactStore;\nstruct MyWrapped;\nimpl ArtifactStore for {self_ty} {{ fn put(&self) {{}} }}\n"
            ),
        )?;
        let err = super::check_composition_root_isolation_with_classification(
            &cls.path,
            &cls_concrete,
            &[],
            &port_manifest,
            &cls_exempt,
        )
        .err()
        .ok_or_else(|| format!("expected non-path impl `{self_ty}` to fail classification"))?;
        assert!(
            err.contains(&format!("demo-consumer::{expected_name}")),
            "self_ty `{self_ty}` expected `{expected_name}`, got: {err}"
        );
    }

    Ok(())
}

#[test]
fn composition_root_catalog_covers_alias_edges_and_error_propagation() -> Result<(), String> {
    use std::fmt::Write as _;

    let concrete = [super::ConcreteRealWorldPort {
        crate_name: "demo-rt",
        type_name: "MyPort",
        defining_file: "crates/demo-rt/src/lib.rs",
        implemented_ports: &[],
    }];

    // 1. Positive edge cases in defining file:
    //    - `mod helper { pub struct Other; }`, `enum OtherEnum { A }` before `MyPort` (L1082, L1153, L1156)
    //    - `type Alias = self::MyPort;` (L787-789)
    //    - `use super::Foo; use super::*; use crate::MyPort; use crate::*;` (L831-846)
    //    - `use self::MyPort as PortAlias;` (L950)
    //    - `impl <Wrapper as HasTarget>::Target {}` (L978)
    //    - consumer `<MyPort as self::UnknownTrait>::foo()` rejected (L131/L138)
    let dir = TempDir::new("comp-root-catalog-edges")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "mod helper { pub struct Other; }\n",
            "enum OtherEnum { A }\n",
            "pub struct MyPort;\n",
            "use super::Foo;\n",
            "use super::*;\n",
            "use crate::MyPort;\n",
            "use crate::OtherAlias;\n",
            "use crate::*;\n",
            "use self::*;\n",
            "use self::MyPort as PortAlias;\n",
            "type Alias = self::MyPort;\n",
            "type OtherAlias = MyPort;\n",
            "type A = Foo;\n",
            "type B = MyPort;\n",
            "type C = UnknownFromGlob;\n",
            "struct Wrapper;\n",
            "trait HasTarget { type Target; }\n",
            "impl <Wrapper as HasTarget>::Target {}\n",
            "impl MyPort {\n",
            "    pub fn make() -> Alias { MyPort }\n",
            "    pub fn make_alias() -> PortAlias { MyPort }\n",
            "    pub fn make_glob() -> C { MyPort }\n",
            "    pub fn make_direct() -> OtherAlias { MyPort }\n",
            "}\n",
        ),
    )?;
    dir.write("crates/demo-consumer/Cargo.toml", "[package]\nname = \"demo-consumer\"\n")?;
    dir.write(
        "crates/demo-consumer/src/lib.rs",
        "pub fn bad() { let _ = <demo_rt::MyPort as self::UnknownTrait>::foo(); }\n",
    )?;
    assert!(super::check_composition_root_isolation_with(&dir.path, &concrete, &[]).is_err());

    // 2. Catalog error propagation: inline mod missing include (L284, L520), bad syntax include (L327, L561),
    //    export depth overflow on lib & bin (L372, L373), invalid Cargo.toml (L590), 9-step alias in root & nested mod (L646, L1124, L1137, L659),
    //    4096-glob resolve overflow on trait impl (L1007, L1111, L659).
    let mut chain = String::new();
    for i in 0..260 {
        let _ = writeln!(chain, "use a{} as a{i};", i + 1);
    }
    let mut g4096 = String::from("pub struct MyPort;\n");
    for i in 0..4096 {
        let _ = writeln!(g4096, "use g{i}::*;");
    }
    g4096.push_str("impl ext::MyTrait for MyPort { fn f(&self) {} }\n");

    let err_dir = TempDir::new("comp-root-catalog-errs")?;
    err_dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    err_dir.write("crates/demo-rt/src/bad_inc.rs", "pub fn (\n")?;
    for bad_lib in [
        "pub struct MyPort;\nmod inner { include!(\"missing.rs\"); }\n".to_owned(),
        "pub struct MyPort;\ninclude!(\"bad_inc.rs\");\n".to_owned(),
        "pub struct MyPort;\npub mod a { pub use super as b; }\n".to_owned(),
        format!("pub struct MyPort;\n{chain}"),
        format!("pub struct MyPort;\nmod outer {{ mod inner {{ {chain} }} }}\n"),
        g4096,
    ] {
        err_dir.write("crates/demo-rt/src/lib.rs", &bad_lib)?;
        assert!(
            super::check_composition_root_isolation_with(&err_dir.path, &concrete, &[]).is_err(),
            "expected catalog error"
        );
    }

    // Bin-only crate with private export cycle (L373).
    let bin_dir = TempDir::new("comp-root-catalog-bin-cyc")?;
    bin_dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    bin_dir
        .write("crates/demo-rt/src/main.rs", "pub struct MyPort;\nmod a { use super as b; }\n")?;
    let bin_concrete = [super::ConcreteRealWorldPort {
        crate_name: "demo-rt",
        type_name: "MyPort",
        defining_file: "crates/demo-rt/src/main.rs",
        implemented_ports: &[],
    }];
    assert!(
        super::check_composition_root_isolation_with(&bin_dir.path, &bin_concrete, &[]).is_err()
    );

    // Invalid Cargo.toml during defining-file discovery (L590) and export catalog building (L353).
    Ok(())
}

#[test]
fn composition_root_catalog_rejects_invalid_manifests_separate_export_errors_and_locked_bins()
-> Result<(), String> {
    let concrete = [super::ConcreteRealWorldPort {
        crate_name: "demo-rt",
        type_name: "MyPort",
        defining_file: "crates/demo-rt/src/lib.rs",
        implemented_ports: &[],
    }];

    let bad_toml = TempDir::new("comp-root-catalog-bad-toml")?;
    bad_toml.write("crates/demo-rt/Cargo.toml", "bad = = =")?;
    bad_toml.write("crates/demo-rt/src/lib.rs", "pub struct MyPort;\n")?;
    assert!(super::check_composition_root_isolation_with(&bad_toml.path, &concrete, &[]).is_err());
    let mut ports_by_crate = std::collections::BTreeMap::new();
    ports_by_crate.insert("demo-rt", concrete.to_vec());
    assert!(
        super::super::composition_root::build_concrete_port_catalog(
            &bad_toml.path,
            &[("demo-rt".to_owned(), bad_toml.path.join("crates/demo-rt"))],
            std::collections::BTreeMap::new(),
            &ports_by_crate,
        )
        .is_err()
    );

    // Export catalog errors when defining file is separate & clean (L284, L327).
    let sep_concrete = [super::ConcreteRealWorldPort {
        crate_name: "demo-rt",
        type_name: "MyPort",
        defining_file: "crates/demo-rt/src/port.rs",
        implemented_ports: &[],
    }];
    let sep_dir = TempDir::new("comp-root-catalog-sep-errs")?;
    sep_dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    sep_dir.write("crates/demo-rt/src/port.rs", "pub struct MyPort;\n")?;
    sep_dir.write("crates/demo-rt/src/bad_inc.rs", "pub fn (\n")?;
    for bad_lib in [
        "pub mod port;\nmod inner { include!(\"missing.rs\"); }\n",
        "pub mod port;\ninclude!(\"bad_inc.rs\");\n",
    ] {
        sep_dir.write("crates/demo-rt/src/lib.rs", bad_lib)?;
        let mut sep_ports = std::collections::BTreeMap::new();
        sep_ports.insert("demo-rt", sep_concrete.to_vec());
        assert!(
            super::super::composition_root::build_concrete_port_catalog(
                &sep_dir.path,
                &[("demo-rt".to_owned(), sep_dir.path.join("crates/demo-rt"))],
                std::collections::BTreeMap::new(),
                &sep_ports,
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        // Unreadable src/bin in port-owning package (L353).
        let locked = TempDir::new("comp-root-catalog-locked-bin")?;
        locked.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
        locked.write("crates/demo-rt/src/lib.rs", "pub struct MyPort;\n")?;
        let bdir = locked.path.join("crates/demo-rt/src/bin");
        fs::create_dir_all(&bdir).map_err(|e| e.to_string())?;
        fs::set_permissions(&bdir, fs::Permissions::from_mode(0o000)).map_err(|e| e.to_string())?;
        let res = super::check_composition_root_isolation_with(&locked.path, &concrete, &[]);
        fs::set_permissions(&bdir, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        assert!(res.is_err());
    }

    Ok(())
}

#[test]
fn composition_root_scanner_covers_branches_visitor_stops_and_macro_edges() -> Result<(), String> {
    let concrete = [super::ConcreteRealWorldPort {
        crate_name: "demo-rt",
        type_name: "MyPort",
        defining_file: "crates/demo-rt/src/port.rs",
        implemented_ports: &[],
    }];
    let port_manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    // Clean scanner edge cases: disjoint same-crate cfg (L168), leading-colon expr/type (L192, L230),
    // `impl NonPort { Self {} }` (L232), `impl ClockPort for <Wrap as Assoc>::Item` (L311, L366),
    // `impl ClockPort for crate::MyImpl` (L312), `impl self::UnknownTrait for MyPort` (L333),
    // `impl core::fmt::Debug for MyType` (L347), `#[cfg(test)] struct Local;` (L575),
    // `_ = 1;` Expr::Infer (L886), `dsl!(let $x + = 1)` spacing alone (L1007).
    let dir = TempDir::new("comp-root-scanner-clean")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write(
        "crates/demo-rt/src/lib.rs",
        concat!(
            "pub trait ClockPort {}\n",
            "#[cfg(feature = \"a\")] pub mod port;\n",
            "#[cfg(not(feature = \"a\"))]\n",
            "pub fn ok_disjoint() { let _ = crate::port::MyPort::new(); }\n",
        ),
    )?;
    dir.write(
        "crates/demo-rt/src/port.rs",
        "pub struct MyPort;\nimpl MyPort { pub fn new() -> Self { Self } }\n",
    )?;
    dir.write("crates/demo-consumer/Cargo.toml", "[package]\nname = \"demo-consumer\"\n")?;
    dir.write(
        "crates/demo-consumer/src/lib.rs",
        concat!(
            "pub struct NonPort;\n",
            "impl NonPort { pub fn f() { let _ = Self {}; } }\n",
            "pub struct MyImpl;\n",
            "pub struct Wrap;\n",
            "pub trait Assoc { type Item; }\n",
            "impl core::fmt::Debug for MyImpl {}\n",
            "impl demo_rt::ClockPort for crate::MyImpl {}\n",
            "impl demo_rt::ClockPort for <Wrap as Assoc>::Item {}\n",
            "impl self::UnknownTrait for demo_rt::port::MyPort {}\n",
            "pub fn misc() {\n",
            "    #[cfg(test)] struct Local;\n",
            "    let _ = ::core::option::Option::<u8>::None;\n",
            "    let _ = ::other_crate::Other {};\n",
            "    _ = 1;\n",
            "    dsl!(let $x + = 1);\n",
            "}\n",
        ),
    )?;
    let exempt = [
        super::ExemptPortImplementation {
            crate_name: "demo-consumer",
            type_name: "MyImpl",
            port_trait: "ClockPort",
            rationale: "test",
        },
        super::ExemptPortImplementation {
            crate_name: "demo-consumer",
            type_name: "<non-path>",
            port_trait: "ClockPort",
            rationale: "test",
        },
    ];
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

    // Mid-expression violation short-circuits: second top-level item (L253), visit_block (L674),
    // visit_arm (L695), visit_field_value (L707), visit_macro (L833), second macro group (L918).
    for viol in [
        "pub fn a() { demo_rt::port::MyPort::new(); }\npub fn b() {}\n",
        "pub fn a() { if demo_rt::port::MyPort::new() { let x = 1; let _ = x; } }\n",
        "pub fn a() { match demo_rt::port::MyPort::new() { _ => {} } }\n",
        "pub struct W { a: u8, b: u8 }\npub fn a() { let _ = W { a: demo_rt::port::MyPort::new(), b: 1 }; }\n",
        "pub fn a() { let _ = (demo_rt::port::MyPort::new(), my_mac!(1)); }\n",
        "pub fn a() { let _ = demo_rt::port::MyPort::new() as my_mac!(u8); }\n",
        "pub fn a() { dsl!(@bad (demo_rt::port::MyPort::new()) (demo_rt::port::MyPort::new())); }\n",
        "pub fn a() { let _ = demo_rt::port::MyPort {}; }\n",
    ] {
        dir.write("crates/demo-consumer/src/lib.rs", viol)?;
        assert!(
            super::check_composition_root_isolation_with(&dir.path, &concrete, &[]).is_err(),
            "expected violation for `{viol}`"
        );
    }

    Ok(())
}

#[test]
fn composition_root_scanner_propagates_all_include_alias_and_glob_overflow_errors()
-> Result<(), String> {
    use std::fmt::Write as _;

    let concrete = [super::ConcreteRealWorldPort {
        crate_name: "demo-rt",
        type_name: "MyPort",
        defining_file: "crates/demo-rt/src/lib.rs",
        implemented_ports: &[],
    }];
    let port_manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    let dir = TempDir::new("comp-root-scanner-errs")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\npub struct MyPort;\n")?;
    dir.write("crates/demo-consumer/Cargo.toml", "[package]\nname = \"demo-consumer\"\n")?;

    let mut chain = String::new();
    for i in 0..260 {
        let _ = writeln!(chain, "use a{} as a{i};", i + 1);
    }
    let mut g4096 = String::new();
    for i in 0..4096 {
        let _ = writeln!(g4096, "use g{i}::*;");
    }

    for bad_consumer in [
        // 4096-glob resolve overflows across file, impl, expr, struct, mod, block, macro
        format!("{g4096}type A = ext::T;\n"),
        format!("{g4096}impl ext::T {{}}\n"),
        format!("{g4096}impl ext::T for () {{}}\n"),
        format!("{g4096}use demo_rt::MyPort;\nimpl ext::T for MyPort {{}}\n"),
        format!("{g4096}pub fn f() {{ let _ = (<ext::T>::foo(), 1); }}\n"),
        format!(
            "{g4096}use demo_rt::MyPort;\npub fn f() {{ let _ = <MyPort as ext::T>::foo(); }}\n"
        ),
        format!("{g4096}pub fn f() {{ let _ = ext::T {{}}; }}\n"),
        format!("mod inner {{ {g4096}type A = ext::T; }}\n"),
        format!("pub fn f() {{ {g4096}type A = ext::T; }}\n"),
        format!("my_mac!(#![allow(unused)] {g4096}type A = ext::T;);\n"),
        // Include / #[path] / 9-step alias propagation across every item, stmt, expr, and macro form
        "const C: () = { include!(\"missing.rs\"); };\n".to_owned(),
        "static S: () = { include!(\"missing.rs\"); };\n".to_owned(),
        "trait T { fn f() { include!(\"missing.rs\"); } }\n".to_owned(),
        "trait T { const C: () = { include!(\"missing.rs\"); }; }\n".to_owned(),
        "trait T { include!(\"missing.rs\"); }\n".to_owned(),
        "struct Foo; impl Foo { fn f() { include!(\"missing.rs\"); } }\n".to_owned(),
        "struct Foo; impl Foo { const C: () = { include!(\"missing.rs\"); }; }\n".to_owned(),
        "struct Foo; impl Foo { include!(\"missing.rs\"); }\n".to_owned(),
        "#[path = 123] mod inner {}\n".to_owned(),
        format!("mod inner {{ {chain} }}\n"),
        "mod inner { include!(\"missing.rs\"); }\n".to_owned(),
        "mod inner { fn f() { include!(\"missing.rs\"); } }\n".to_owned(),
        "#[path = 123] mod sub;\n".to_owned(),
        format!("pub fn f() {{ {chain} }}\n"),
        "pub fn f() { include!(\"missing.rs\"); }\n".to_owned(),
        "pub fn f(y: Option<u8>) { let Some(_) = y else { include!(\"missing.rs\"); return; }; }\n"
            .to_owned(),
        "pub fn f() { fn inner() { include!(\"missing.rs\"); } }\n".to_owned(),
        "pub fn f() { let _ = ({ include!(\"missing.rs\"); }, 1); }\n".to_owned(),
        "pub fn f() { ({ include!(\"missing.rs\"); }, 1); }\n".to_owned(),
        "pub fn f() { my_mac!(include!(\"missing.rs\")); }\n".to_owned(),
        "my_mac!(include!(\"missing.rs\"));\n".to_owned(),
        "my_mac!(include!(\"missing.rs\"); 2);\n".to_owned(),
        "my_mac!(1; include!(\"missing.rs\"));\n".to_owned(),
        format!("my_mac!(#![allow(unused)] {chain});\n"),
        "dsl!(include!(\"missing.rs\") => @bad);\n".to_owned(),
        "dsl!(@bad => include!(\"missing.rs\"));\n".to_owned(),
        "dsl!(include!(\"missing.rs\") = @bad);\n".to_owned(),
        "dsl!(let $x = include!(\"missing.rs\"));\n".to_owned(),
        "dsl!(@bad (include!(\"missing.rs\")));\n".to_owned(),
        "macro_rules! m { () => { include!(\"missing.rs\") }; }\n".to_owned(),
    ] {
        dir.write("crates/demo-consumer/src/lib.rs", &bad_consumer)?;
        assert!(
            super::check_composition_root_isolation_with_classification(
                &dir.path,
                &concrete,
                &[],
                &port_manifest,
                &[],
            )
            .is_err(),
            "expected scanner error for case: {bad_consumer}"
        );
    }

    // `impl ext::T for MyPort` with empty `port_manifest` (record_port_impls = false) hits L377.
    dir.write(
        "crates/demo-consumer/src/lib.rs",
        &format!("{g4096}use demo_rt::MyPort;\nimpl ext::T for MyPort {{}}\n"),
    )?;
    assert!(super::check_composition_root_isolation_with(&dir.path, &concrete, &[]).is_err());

    Ok(())
}

#[test]
fn composition_root_scanner_handles_malformed_and_trailing_repeat_macro_tokens()
-> Result<(), String> {
    let concrete = [super::ConcreteRealWorldPort {
        crate_name: "demo-rt",
        type_name: "MyPort",
        defining_file: "crates/demo-rt/src/lib.rs",
        implemented_ports: &[],
    }];
    let port_manifest = [super::PublicTraitManifestEntry {
        crate_name: "demo-rt",
        trait_name: "ClockPort",
        kind: super::PublicTraitKind::Port,
    }];

    let dir = TempDir::new("comp-root-scanner-repeat-mac")?;
    dir.write("crates/demo-rt/Cargo.toml", "[package]\nname = \"demo-rt\"\n")?;
    dir.write("crates/demo-rt/src/lib.rs", "pub trait ClockPort {}\npub struct MyPort;\n")?;
    dir.write("crates/demo-consumer/Cargo.toml", "[package]\nname = \"demo-consumer\"\n")?;

    for ok_mac in ["my_mac!(1; let);\n", "my_mac!(1; 2 3);\n"] {
        dir.write("crates/demo-consumer/src/lib.rs", ok_mac)?;
        assert_eq!(
            super::check_composition_root_isolation_with_classification(
                &dir.path,
                &concrete,
                &[],
                &port_manifest,
                &[],
            ),
            Ok(())
        );
    }

    Ok(())
}
