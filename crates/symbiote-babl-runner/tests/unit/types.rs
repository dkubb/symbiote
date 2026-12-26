use core::num::{NonZeroU16, NonZeroU32};
use core::str::FromStr as _;
use std::fs::{self, OpenOptions};
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_babl_runner::{
    OutputFormat, PlanPath, PollIntervalMs, RunnerError, SeedCount, lock_exclusive_file,
};

static TYPES_UNIT_TMP: AtomicU64 = AtomicU64::new(0);

#[test]
fn validates_shared_domains_and_exclusive_file_locking() {
    assert_eq!(OutputFormat::from_str("text"), Ok(OutputFormat::Text));
    assert_eq!(OutputFormat::from_str("json"), Ok(OutputFormat::Json));
    assert!(OutputFormat::from_str("yaml").is_err());

    assert!(PlanPath::try_new("plan.yaml".to_owned()).is_ok());
    assert!(PlanPath::try_new("   ".to_owned()).is_err());

    let poll = NonZeroU16::new(50).and_then(|n| PollIntervalMs::try_new(n).ok());
    assert_eq!(poll.map(PollIntervalMs::as_u16), Some(50));
    assert_eq!(poll.map(PollIntervalMs::as_u64), Some(50));
    assert!(NonZeroU16::new(60_001).is_some_and(|n| PollIntervalMs::try_new(n).is_err()));

    let seeds = NonZeroU32::new(25).and_then(|n| SeedCount::try_new(n).ok());
    assert_eq!(seeds.map(SeedCount::as_u32), Some(25));
    assert_eq!(seeds.map(SeedCount::as_u64), Some(25));
    assert!(NonZeroU32::new(100_001).is_some_and(|n| SeedCount::try_new(n).is_err()));

    let n = TYPES_UNIT_TMP.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir()
        .join(format!("symbiote-babl-runner-types-unit-{}-{n}.lock", std::process::id()));
    if let (Ok(first), Ok(second), Ok(third)) = (
        OpenOptions::new().create(true).read(true).append(true).open(&path),
        OpenOptions::new().read(true).append(true).open(&path),
        OpenOptions::new().read(true).append(true).open(&path),
    ) {
        let g1 = lock_exclusive_file(first, "lock test");
        assert!(g1.is_ok());
        if let Ok(mut guard) = g1 {
            assert!(guard.file().metadata().is_ok());
            assert!(guard.file_mut().metadata().is_ok());
            assert!(matches!(
                lock_exclusive_file(second, "lock test"),
                Err(RunnerError::Io { operation: "lock test", .. })
            ));
            drop(guard);
        }
        assert!(lock_exclusive_file(third, "lock test").is_ok());
    }
    drop(fs::remove_file(&path));
}

mod lock_exclusive_file {
    use super::*;

    #[test]
    fn enforces_single_writer_exclusion_and_releases_lock_on_drop() {
        let n = TYPES_UNIT_TMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-babl-runner-lock-unit-{}-{n}.lock", std::process::id()));
        if let (Ok(f1), Ok(f2), Ok(f3)) = (
            OpenOptions::new().create(true).read(true).append(true).open(&path),
            OpenOptions::new().read(true).append(true).open(&path),
            OpenOptions::new().read(true).append(true).open(&path),
        ) {
            let g1 = symbiote_babl_runner::lock_exclusive_file(f1, "rti-lock");
            assert!(g1.is_ok());
            if let Ok(mut guard) = g1 {
                assert!(guard.file().metadata().is_ok());
                assert!(guard.file_mut().metadata().is_ok());
                let contended = symbiote_babl_runner::lock_exclusive_file(f2, "rti-lock");
                assert!(matches!(
                    contended,
                    Err(RunnerError::Io { operation: "rti-lock", ref detail }) if !detail.is_empty()
                ));
                drop(guard);
            }
            assert!(symbiote_babl_runner::lock_exclusive_file(f3, "rti-lock").is_ok());
        }
        drop(fs::remove_file(&path));
    }
}
