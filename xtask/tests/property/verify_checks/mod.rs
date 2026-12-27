use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    ALLOWLIST_PROVENANCE_DESCRIPTORS, RatchetVerifyCheck, VERIFY_CHECK_DESCRIPTORS, run_all,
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
            let path = base.join(format!("symbiote-prop-vmod-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(format!("create_dir failed: {err}")),
            }
        }
        Err("exhausted temp dir attempts".to_owned())
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

proptest! {
    #[test]
    fn verify_check_and_allowlist_manifests_have_unique_nonempty_provenance_metadata(
        check_idx in 0usize..VERIFY_CHECK_DESCRIPTORS.len(),
        allow_idx in 0usize..ALLOWLIST_PROVENANCE_DESCRIPTORS.len(),
    ) {
        let check = VERIFY_CHECK_DESCRIPTORS[check_idx];
        prop_assert!(!check.name.trim().is_empty());
        prop_assert!(!check.rule.trim().is_empty());
        prop_assert!(!check.distinction.trim().is_empty());
        prop_assert!(!check.origin_task.trim().is_empty());
        prop_assert!(!check.enforcement_owner.trim().is_empty());
        prop_assert!(!check.revisit_when.trim().is_empty());

        let allow = ALLOWLIST_PROVENANCE_DESCRIPTORS[allow_idx];
        prop_assert!(!allow.name.trim().is_empty());
        prop_assert!(!allow.source_file.trim().is_empty());
        prop_assert!(!allow.origin_task.trim().is_empty());
        prop_assert!(!allow.enforcement_owner.trim().is_empty());
        prop_assert!(!allow.revisit_when.trim().is_empty());

        let unique_checks: BTreeSet<&str> =
            VERIFY_CHECK_DESCRIPTORS.iter().map(|d| d.name).collect();
        prop_assert_eq!(unique_checks.len(), VERIFY_CHECK_DESCRIPTORS.len());

        let unique_allows: BTreeSet<&str> =
            ALLOWLIST_PROVENANCE_DESCRIPTORS.iter().map(|d| d.name).collect();
        prop_assert_eq!(unique_allows.len(), ALLOWLIST_PROVENANCE_DESCRIPTORS.len());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1))]

    #[test]
    fn run_all_succeeds_on_workspace_root_and_fails_closed_on_empty_root(
        label in "[a-z]{3,8}",
    ) {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let Some(repo_root) = manifest_dir.parent() else {
            return Err(TestCaseError::fail("xtask manifest dir missing parent"));
        };
        let live_res = run_all(repo_root, None);
        prop_assert!(live_res.is_ok(), "run_all failed on workspace root: {:?}", live_res);

        let single_ok = run_all(repo_root, Some(RatchetVerifyCheck::NoPersonalPaths));
        prop_assert!(single_ok.is_ok(), "single check failed on workspace root: {:?}", single_ok);

        let empty = PropTempDir::new(&label).map_err(TestCaseError::fail)?;
        let empty_res = run_all(&empty.path, None);
        prop_assert!(empty_res.is_err());
        let empty_single_err =
            run_all(&empty.path, Some(RatchetVerifyCheck::GlossaryForbiddenSynonyms));
        prop_assert!(empty_single_err.is_err());
        let empty_single_ok = run_all(&empty.path, Some(RatchetVerifyCheck::NoPersonalPaths));
        prop_assert!(empty_single_ok.is_ok());
    }
}
