//! Property tests for [`crate::sync_probe`].

use std::fs::{self, OpenOptions};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{Synced, truncate_and_sync_file, write_and_sync_file};

static NEXT_PROP_ID: AtomicU64 = AtomicU64::new(1);

proptest! {
    #[test]
    fn write_and_truncate_preserve_exact_prefix_length(
        initial in proptest::collection::vec(any::<u8>(), 0..64),
        suffix in proptest::collection::vec(any::<u8>(), 0..64),
    ) {
        let seq = NEXT_PROP_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "symbiote-sync-probe-prop-{}-{seq}",
            std::process::id()
        ));
        let checked = (|| -> Option<()> {
            fs::write(&path, &initial).ok()?;
            let mut file = OpenOptions::new().read(true).append(true).open(&path).ok()?;
            let Synced { .. } = write_and_sync_file(&mut file, &suffix).ok()?;
            let mut expected = initial.clone();
            expected.extend_from_slice(&suffix);
            if fs::read(&path).ok()? != expected {
                return None;
            }
            let cut_len = u64::try_from(initial.len()).ok()?;
            let Synced { .. } = truncate_and_sync_file(&mut file, cut_len).ok()?;
            if fs::read(&path).ok()? != initial {
                return None;
            }
            Some(())
        })();
        drop(fs::remove_file(&path));
        prop_assert_eq!(checked, Some(()));
    }
}
