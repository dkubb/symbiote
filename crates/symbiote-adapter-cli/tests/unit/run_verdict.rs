use super::{RunVerdict, StoppedRun};

mod stopped_run {
    use super::*;

    mod verdict {
        use super::*;

        #[test]
        fn prioritizes_prior_failure_then_timeout_then_result_then_cancel() {
            assert_eq!(StoppedRun::<u8, u8>::Failed(7).verdict(false), RunVerdict::StoppedFor(7));
            assert_eq!(StoppedRun::<u8, u8>::Failed(7).verdict(true), RunVerdict::StoppedFor(7));
            assert_eq!(StoppedRun::<u8, u8>::Finished(3).verdict(false), RunVerdict::Result(3));
            assert_eq!(StoppedRun::<u8, u8>::Finished(3).verdict(true), RunVerdict::TimedOut);
            assert_eq!(
                StoppedRun::<u8, u8>::Cancelled(9).verdict(false),
                RunVerdict::StoppedFor(9)
            );
            assert_eq!(StoppedRun::<u8, u8>::Cancelled(9).verdict(true), RunVerdict::TimedOut);
        }
    }
}
