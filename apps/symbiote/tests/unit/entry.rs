use std::io;
use std::process::ExitCode;

use super::emit_cli_result;
use crate::{
    AppError, BudgetStopResumability, CliParseError, EXIT_CODE_IN_DOUBT, EXIT_CODE_RESUMABLE_STOP,
    EXIT_CODE_USAGE, InDoubtJobList, MaxBlockedPolls, MaxTicks,
};

struct FailingWriter {
    write_error: Option<io::ErrorKind>,
    flush_error: Option<io::ErrorKind>,
}

impl io::Write for FailingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(kind) = self.write_error {
            return Err(io::Error::new(kind, "simulated write failure"));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(kind) = self.flush_error {
            return Err(io::Error::new(kind, "simulated flush failure"));
        }
        Ok(())
    }
}

mod emit_cli_result {
    use super::*;

    #[test]
    fn handles_normal_output_broken_pipes_and_io_errors_without_panicking() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(
            emit_cli_result(Ok("{\"type\":\"object\"}".to_owned()), &mut out, &mut err),
            ExitCode::SUCCESS
        );
        assert_eq!(out, b"{\"type\":\"object\"}\n");
        assert_eq!(err, [] as [u8; 0]);

        let mut broken_out =
            FailingWriter { write_error: Some(io::ErrorKind::BrokenPipe), flush_error: None };
        let mut err_buf = Vec::new();
        assert_eq!(
            emit_cli_result(Ok("payload".to_owned()), &mut broken_out, &mut err_buf),
            ExitCode::SUCCESS
        );
        assert_eq!(err_buf, [] as [u8; 0]);

        let mut broken_flush =
            FailingWriter { write_error: None, flush_error: Some(io::ErrorKind::BrokenPipe) };
        assert_eq!(
            emit_cli_result(Ok("payload".to_owned()), &mut broken_flush, &mut err_buf),
            ExitCode::SUCCESS
        );
        assert_eq!(err_buf, [] as [u8; 0]);

        let mut io_fail_out =
            FailingWriter { write_error: Some(io::ErrorKind::WriteZero), flush_error: None };
        assert_eq!(
            emit_cli_result(Ok("payload".to_owned()), &mut io_fail_out, &mut err_buf),
            ExitCode::FAILURE
        );
        let err_text = String::from_utf8_lossy(&err_buf);
        assert!(err_text.contains("error: failed to write stdout:"));

        let mut normal_out = Vec::new();
        let mut normal_err = Vec::new();
        assert_eq!(
            emit_cli_result(
                Err(AppError::MissingConfig("OPENRESPONSES_MODEL")),
                &mut normal_out,
                &mut normal_err,
            ),
            ExitCode::FAILURE
        );
        assert_eq!(normal_out, [] as [u8; 0]);
        assert!(
            String::from_utf8_lossy(&normal_err)
                .contains("error: missing required configuration: OPENRESPONSES_MODEL")
        );

        let mut broken_err =
            FailingWriter { write_error: Some(io::ErrorKind::BrokenPipe), flush_error: None };
        assert_eq!(
            emit_cli_result(
                Err(AppError::MissingConfig("OPENRESPONSES_MODEL")),
                &mut normal_out,
                &mut broken_err,
            ),
            ExitCode::FAILURE
        );
    }

    #[test]
    fn maps_exit_codes_for_parse_resumable_transient_and_in_doubt_errors() {
        let mut normal_out = Vec::new();
        let mut normal_err = Vec::new();

        // Distinct POSIX exit codes: 2 = usage/parse, 3 = resumable budget stop,
        // 1 = transient in-memory budget stop, 4 = in-doubt.
        assert_eq!(
            emit_cli_result(
                Err(AppError::Parse(CliParseError::MissingSubcommand)),
                &mut normal_out,
                &mut normal_err,
            ),
            ExitCode::from(EXIT_CODE_USAGE)
        );
        assert_eq!(
            emit_cli_result(
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<10>(),
                    resumability: BudgetStopResumability::Resumable,
                }),
                &mut normal_out,
                &mut normal_err,
            ),
            ExitCode::from(EXIT_CODE_RESUMABLE_STOP)
        );
        assert_eq!(
            emit_cli_result(
                Err(AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<10>(),
                    resumability: BudgetStopResumability::Transient,
                }),
                &mut normal_out,
                &mut normal_err,
            ),
            ExitCode::FAILURE
        );
        assert_eq!(
            emit_cli_result(
                Err(AppError::BlockedPollBudgetExceeded {
                    limit: MaxBlockedPolls::const_new::<10>(),
                    resumability: BudgetStopResumability::Resumable,
                }),
                &mut normal_out,
                &mut normal_err,
            ),
            ExitCode::from(EXIT_CODE_RESUMABLE_STOP)
        );
        assert_eq!(
            emit_cli_result(
                Err(AppError::BlockedPollBudgetExceeded {
                    limit: MaxBlockedPolls::const_new::<10>(),
                    resumability: BudgetStopResumability::Transient,
                }),
                &mut normal_out,
                &mut normal_err,
            ),
            ExitCode::FAILURE
        );
        let in_doubt = InDoubtJobList::try_new(Vec::new());
        if let Ok(list) = in_doubt {
            assert_eq!(
                emit_cli_result(Err(AppError::JobsInDoubt(list)), &mut normal_out, &mut normal_err,),
                ExitCode::from(EXIT_CODE_IN_DOUBT)
            );
        }
    }
}
