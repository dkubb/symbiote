use core::num::{NonZeroU16, NonZeroU32};
use core::str::FromStr as _;
use std::fs::{self, OpenOptions};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use symbiote_babl_runner::{
    OutputFormat, PlanPath, PollIntervalMs, RunnerError, SeedCount, lock_exclusive_file,
};

static TYPES_PROP_TMP: AtomicU64 = AtomicU64::new(0);

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn shared_domains_and_exclusive_lock_enforce_bounds(
        poll_raw in 1u16..=60_000,
        seed_raw in 1u32..=100_000,
    ) {
        prop_assert_eq!(OutputFormat::from_str("text"), Ok(OutputFormat::Text));
        prop_assert_eq!(OutputFormat::from_str("json"), Ok(OutputFormat::Json));
        prop_assert!(PlanPath::try_new("plan.yaml".to_owned()).is_ok());

        if let Some(nz) = NonZeroU16::new(poll_raw)
            && let Ok(p) = PollIntervalMs::try_new(nz)
        {
            prop_assert_eq!(p.as_u16(), poll_raw);
            prop_assert_eq!(p.as_u64(), u64::from(poll_raw));
        }
        if let Some(nz) = NonZeroU32::new(seed_raw)
            && let Ok(s) = SeedCount::try_new(nz)
        {
            prop_assert_eq!(s.as_u32(), seed_raw);
            prop_assert_eq!(s.as_u64(), u64::from(seed_raw));
        }

        let n = TYPES_PROP_TMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-babl-runner-types-prop-{}-{n}.lock", std::process::id()));
        if let (Ok(first), Ok(second), Ok(third)) = (
            OpenOptions::new().create(true).read(true).append(true).open(&path),
            OpenOptions::new().create(true).read(true).append(true).open(&path),
            OpenOptions::new().create(true).read(true).append(true).open(&path),
        ) {
            let g1 = lock_exclusive_file(first, "lock prop");
            prop_assert!(g1.is_ok());
            if let Ok(mut guard) = g1 {
                prop_assert!(guard.file().metadata().is_ok());
                prop_assert!(guard.file_mut().metadata().is_ok());
                let contended = matches!(
                    lock_exclusive_file(second, "lock prop"),
                    Err(RunnerError::Io { operation: "lock prop", .. })
                );
                prop_assert!(contended);
                drop(guard);
            }
            prop_assert!(lock_exclusive_file(third, "lock prop").is_ok());
        }
        drop(fs::remove_file(&path));
    }
}

mod lock_exclusive_file {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn rejects_concurrent_lock_and_allows_reacquire_after_drop(tag in 1u16..1000) {
            let n = TYPES_PROP_TMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "symbiote-babl-runner-lock-prop-{}-{tag}-{n}.lock",
                std::process::id()
            ));
            if let (Ok(f1), Ok(f2), Ok(f3)) = (
                OpenOptions::new().create(true).read(true).append(true).open(&path),
                OpenOptions::new().create(true).read(true).append(true).open(&path),
                OpenOptions::new().create(true).read(true).append(true).open(&path),
            ) {
                let g1 = symbiote_babl_runner::lock_exclusive_file(f1, "prop-rti-lock");
                prop_assert!(g1.is_ok());
                if let Ok(mut guard) = g1 {
                    prop_assert!(guard.file().metadata().is_ok());
                    prop_assert!(guard.file_mut().metadata().is_ok());
                    let contended = matches!(
                        symbiote_babl_runner::lock_exclusive_file(f2, "prop-rti-lock"),
                        Err(RunnerError::Io { operation: "prop-rti-lock", ref detail })
                            if !detail.is_empty()
                    );
                    prop_assert!(contended);
                    drop(guard);
                }
                prop_assert!(
                    symbiote_babl_runner::lock_exclusive_file(f3, "prop-rti-lock").is_ok()
                );
            }
            drop(fs::remove_file(&path));
        }
    }
}
