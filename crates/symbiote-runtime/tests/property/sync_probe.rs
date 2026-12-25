//! Property tests for [`crate::sync_probe`].

use std::fs::{self, OpenOptions};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{Synced, sync_all, sync_data, truncate_and_sync_file, write_and_sync_file};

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
            sync_all(&file).ok()?;
            sync_data(&file).ok()?;
            #[cfg(feature = "sync-probe")]
            {
                use std::rc::Rc;
                use std::sync::atomic::AtomicUsize;

                let hits = Rc::new(AtomicUsize::new(0));
                let hits_c = Rc::clone(&hits);
                let out = super::with_sync(
                    Rc::new(move |_| {
                        let _ = hits_c.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    }),
                    || sync_all(&file),
                );
                out.ok()?;
                if hits.load(Ordering::Relaxed) != 1 {
                    return None;
                }
                let err_out = super::with_sync(
                    Rc::new(|_| Err(std::io::Error::other("injected-sync"))),
                    || sync_data(&file),
                );
                if err_out.is_ok() {
                    return None;
                }
            }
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
            // Write and truncate on a read-only file fail closed before sync.
            let mut ro = fs::File::open(&path).ok()?;
            if write_and_sync_file(&mut ro, b"x").is_ok()
                || truncate_and_sync_file(&mut ro, 0).is_ok()
            {
                return None;
            }
            Some(())
        })();
        drop(fs::remove_file(&path));
        prop_assert_eq!(checked, Some(()));
    }
}
