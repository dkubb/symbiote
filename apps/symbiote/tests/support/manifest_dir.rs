//! Fail-closed verification that test binaries read files from their own checkout.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

fn check_absent_marker(path: &Path, err: &io::Error) -> Result<(), String> {
    if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) {
        Ok(())
    } else {
        Err(format!("cannot inspect checkout marker `{}`: {err}", path.display()))
    }
}

fn has_checkout_root_markers(dir: &Path) -> Result<bool, String> {
    let git_path = dir.join(".git");
    match fs::symlink_metadata(&git_path) {
        Ok(_) => return Ok(true),
        Err(err) => check_absent_marker(&git_path, &err)?,
    }
    let manifest_path = dir.join("xtask/Cargo.toml");
    match fs::metadata(&manifest_path) {
        Ok(meta) => Ok(meta.is_file()),
        Err(err) => {
            check_absent_marker(&manifest_path, &err)?;
            Ok(false)
        }
    }
}

fn any_ancestor_has_checkout_root_markers<'a>(
    ancestors: impl Iterator<Item = &'a Path>,
) -> Result<bool, String> {
    for ancestor in ancestors {
        if has_checkout_root_markers(ancestor)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn verify_manifest_dir_in(
    compiled_dir: &Path,
    runtime_dir: Option<&Path>,
    current_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let compiled = fs::canonicalize(compiled_dir).map_err(|err| {
        format!(
            "cannot canonicalize compiled manifest directory `{}`: {err}",
            compiled_dir.display()
        )
    })?;
    let compiled_root = compiled.parent().and_then(Path::parent).ok_or_else(|| {
        format!("compiled manifest directory `{}` has no repository root", compiled.display())
    })?;
    if let Some(runtime_raw) = runtime_dir {
        let runtime = fs::canonicalize(runtime_raw).map_err(|err| {
            format!(
                "cannot canonicalize runtime CARGO_MANIFEST_DIR `{}`: {err}",
                runtime_raw.display()
            )
        })?;
        if runtime != compiled {
            return Err(format!(
                "test binary was built for manifest `{}`, not `{}`. Use a separate CARGO_TARGET_DIR per checkout or force a rebuild with `cargo clean -p symbiote`.",
                compiled.display(),
                runtime.display(),
            ));
        }
    }
    let current_dir = current_dir.ok_or_else(|| {
        "current directory is unavailable. Change into the target checkout before running tests."
            .to_owned()
    })?;
    let canonical_dir = fs::canonicalize(current_dir).map_err(|err| {
        format!("cannot canonicalize current directory `{}`: {err}", current_dir.display())
    })?;
    if canonical_dir != compiled_root {
        if has_checkout_root_markers(&canonical_dir)? {
            return Err(format!(
                "test binary was built for checkout `{}` (manifest `{}`), and current directory `{}` is another checkout root. Change into the target checkout before running tests, use a separate CARGO_TARGET_DIR per checkout, or force a rebuild with `cargo clean -p symbiote`.",
                compiled_root.display(),
                compiled.display(),
                current_dir.display(),
            ));
        }
        let marked_compiled_root =
            if has_checkout_root_markers(compiled_root)? { Some(compiled_root) } else { None };
        let inside_other_checkout = any_ancestor_has_checkout_root_markers(
            canonical_dir
                .ancestors()
                .take_while(|ancestor| marked_compiled_root != Some(*ancestor))
                .skip(1),
        )?;
        if inside_other_checkout {
            return Err(format!(
                "test binary was built for checkout `{}` (manifest `{}`), and current directory `{}` is inside another checkout rather than at its root. Change into the target checkout before running tests, use a separate CARGO_TARGET_DIR per checkout, or force a rebuild with `cargo clean -p symbiote`.",
                compiled_root.display(),
                compiled.display(),
                current_dir.display(),
            ));
        }
        let inside_compiled =
            marked_compiled_root.is_some_and(|root| canonical_dir.starts_with(root));
        if runtime_dir.is_none() && !inside_compiled {
            return Err(format!(
                "test binary was built for checkout `{}` (manifest `{}`), and CARGO_MANIFEST_DIR is unset while current directory `{}` is outside any checkout. Change into the target checkout before running tests, use a separate CARGO_TARGET_DIR per checkout, or force a rebuild with `cargo clean -p symbiote`.",
                compiled_root.display(),
                compiled.display(),
                current_dir.display(),
            ));
        }
    }
    Ok(compiled)
}

pub(crate) fn verified_manifest_dir() -> Result<PathBuf, String> {
    let runtime = std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from);
    let cwd = std::env::current_dir().ok();
    verify_manifest_dir_in(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        runtime.as_deref(),
        cwd.as_deref(),
    )
}

#[test]
fn manifest_dir_guard_refuses_mismatched_runtime_and_other_or_nested_checkout() -> Result<(), String>
{
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    struct TempGuard(PathBuf);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    let temp_base = fs::canonicalize(std::env::temp_dir()).map_err(|err| err.to_string())?;
    let root = temp_base.join(format!(
        "symbiote-app-manifest-guard-{}-{}",
        std::process::id(),
        TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&root).map_err(|err| err.to_string())?;
    let _guard = TempGuard(root.clone());

    let fixture_root = root.join("target");
    let compiled_root = fixture_root.join("checkout-a");
    let compiled_manifest = compiled_root.join("apps/symbiote");
    let compiled_subdir = compiled_root.join("crates");
    let nested_root = compiled_root.join(".worktrees/b");
    let nested_subdir = nested_root.join("crates");
    let other_dir = fixture_root.join("checkout-b");
    let other_manifest = other_dir.join("apps/symbiote");
    let other_subdir = other_dir.join("crates");
    for dir in
        [&compiled_manifest, &compiled_subdir, &nested_subdir, &other_manifest, &other_subdir]
    {
        fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    }
    for (file, body) in [
        (compiled_root.join(".git"), "gitdir: /tmp/fake-a\n"),
        (nested_root.join(".git"), "gitdir: ../../../.git/worktrees/b\n"),
        (other_dir.join(".git"), "gitdir: /tmp/fake-b\n"),
        (compiled_subdir.join("xtask"), "not a dir\n"),
    ] {
        fs::write(file, body).map_err(|err| err.to_string())?;
    }

    let canonical_manifest = fs::canonicalize(&compiled_manifest).map_err(|err| err.to_string())?;
    let fs_root = canonical_manifest.ancestors().last().ok_or("no filesystem root")?;
    for cwd in [&compiled_root, &compiled_subdir] {
        for rt in [Some(compiled_manifest.as_path()), None] {
            assert_eq!(
                verify_manifest_dir_in(&compiled_manifest, rt, Some(cwd)),
                Ok(canonical_manifest.clone())
            );
        }
    }
    if !has_checkout_root_markers(fs_root)? {
        assert_eq!(
            verify_manifest_dir_in(&compiled_manifest, Some(&compiled_manifest), Some(fs_root)),
            Ok(canonical_manifest.clone())
        );
        let err = verify_manifest_dir_in(&compiled_manifest, None, Some(fs_root))
            .err()
            .ok_or("expected unset outside checkout to refuse")?;
        assert!(
            err.contains("CARGO_MANIFEST_DIR is unset") && err.contains("outside any checkout")
        );
    }

    let mismatch = verify_manifest_dir_in(&compiled_manifest, Some(&other_manifest), None)
        .err()
        .ok_or("expected mismatched runtime manifest to refuse")?;
    assert!(mismatch.contains("CARGO_TARGET_DIR") && mismatch.contains("cargo clean -p symbiote"));

    for (bad_cwd, expected) in [
        (&other_dir, "another checkout root"),
        (&nested_root, "another checkout root"),
        (&other_subdir, "inside another checkout rather than at its root"),
        (&nested_subdir, "inside another checkout rather than at its root"),
    ] {
        for rt in [Some(compiled_manifest.as_path()), None] {
            let err = verify_manifest_dir_in(&compiled_manifest, rt, Some(bad_cwd))
                .err()
                .ok_or("expected foreign or nested checkout to refuse")?;
            assert!(err.contains(expected), "unexpected error: {err}");
        }
    }
    let missing_dir = fixture_root.join("missing-cwd");
    for (rt, cwd) in [
        (Some(compiled_manifest.as_path()), None),
        (Some(compiled_manifest.as_path()), Some(missing_dir.as_path())),
        (None, None),
    ] {
        assert!(verify_manifest_dir_in(&compiled_manifest, rt, cwd).is_err());
    }

    #[cfg(unix)]
    {
        let broken_subdir = compiled_root.join("broken/sub");
        fs::create_dir_all(compiled_root.join("broken/xtask")).map_err(|err| err.to_string())?;
        fs::create_dir_all(&broken_subdir).map_err(|err| err.to_string())?;
        std::os::unix::fs::symlink("Cargo.toml", compiled_root.join("broken/xtask/Cargo.toml"))
            .map_err(|err| err.to_string())?;
        let marker_err = verify_manifest_dir_in(&compiled_manifest, None, Some(&broken_subdir))
            .err()
            .ok_or("expected marker I/O error to refuse fail-closed")?;
        assert!(marker_err.contains("cannot inspect checkout marker"));
    }

    Ok(())
}
