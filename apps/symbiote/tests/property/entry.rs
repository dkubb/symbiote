use std::io;
use std::process::ExitCode;

use proptest::prelude::*;

use super::emit_cli_result;
use crate::{
    AppError, BudgetStopResumability, CliParseError, EXIT_CODE_IN_DOUBT, EXIT_CODE_INTERRUPTED,
    EXIT_CODE_RESUMABLE_STOP, EXIT_CODE_USAGE, InDoubtJobList, MaxBlockedPolls, MaxTicks,
    OutputFormat, format_cli_error,
};

struct PropWriter {
    buf: Vec<u8>,
    write_err: Option<io::ErrorKind>,
    flush_err: Option<io::ErrorKind>,
}

impl PropWriter {
    fn new(write_err: Option<io::ErrorKind>, flush_err: Option<io::ErrorKind>) -> Self {
        Self { buf: Vec::new(), write_err, flush_err }
    }
}

impl io::Write for PropWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(kind) = self.write_err {
            return Err(io::Error::new(kind, "prop write error"));
        }
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(kind) = self.flush_err {
            return Err(io::Error::new(kind, "prop flush error"));
        }
        Ok(())
    }
}

mod emit_cli_result_props {
    use super::*;

    proptest! {
        #[test]
        fn preserves_exit_code_pipe_safety_and_error_formatting(
            payload in "[a-zA-Z0-9 _.:-]{1,48}",
            use_json in any::<bool>(),
            stdout_mode in 0u8..5,
            stderr_broken in any::<bool>(),
            err_case in 0u8..9,
        ) {
            let format = if use_json { OutputFormat::Json } else { OutputFormat::Text };
            let (write_err, flush_err) = match stdout_mode {
                0 => (None, None),
                1 => (Some(io::ErrorKind::BrokenPipe), None),
                2 => (None, Some(io::ErrorKind::BrokenPipe)),
                3 => (Some(io::ErrorKind::WriteZero), None),
                _ => (None, Some(io::ErrorKind::PermissionDenied)),
            };
            let stderr_err = if stderr_broken { Some(io::ErrorKind::BrokenPipe) } else { None };
            let mut out = PropWriter::new(write_err, flush_err);
            let mut err = PropWriter::new(stderr_err, None);
            let ok_code = emit_cli_result(Ok(payload.clone()), format, &mut out, &mut err);
            match stdout_mode {
                0 => {
                    prop_assert_eq!(ok_code, ExitCode::SUCCESS);
                    prop_assert_eq!(out.buf, format!("{payload}\n").into_bytes());
                    prop_assert!(err.buf.is_empty());
                }
                1 | 2 => {
                    prop_assert_eq!(ok_code, ExitCode::SUCCESS);
                    prop_assert!(err.buf.is_empty());
                }
                _ => {
                    prop_assert_eq!(ok_code, ExitCode::FAILURE);
                    if !stderr_broken {
                        let rendered = String::from_utf8_lossy(&err.buf);
                        if use_json {
                            let parsed = serde_json::from_str::<serde_json::Value>(&rendered);
                            prop_assert!(parsed.is_ok());
                            if let Ok(val) = parsed {
                                prop_assert_eq!(val["format_version"].as_u64(), Some(1));
                                prop_assert_eq!(val["error"]["kind"].as_str(), Some("io"));
                            }
                        } else {
                            prop_assert!(rendered.contains("error: failed to write stdout:"));
                        }
                    }
                }
            }

            let app_err = match err_case {
                0 => AppError::Parse(CliParseError::MissingSubcommand),
                1 => AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<4>(),
                    resumability: BudgetStopResumability::Resumable,
                },
                2 => AppError::TickBudgetExceeded {
                    limit: MaxTicks::const_new::<4>(),
                    resumability: BudgetStopResumability::Transient,
                },
                3 => AppError::BlockedPollBudgetExceeded {
                    limit: MaxBlockedPolls::const_new::<4>(),
                    resumability: BudgetStopResumability::Resumable,
                },
                4 => AppError::BlockedPollBudgetExceeded {
                    limit: MaxBlockedPolls::const_new::<4>(),
                    resumability: BudgetStopResumability::Transient,
                },
                5 => AppError::JobsInDoubt(InDoubtJobList::default()),
                6 => AppError::Interrupted { resumability: crate::InterruptResumability::Clean(BudgetStopResumability::Resumable) },
                7 => AppError::Interrupted { resumability: crate::InterruptResumability::Clean(BudgetStopResumability::Transient) },
                _ => AppError::MissingConfig("OPENRESPONSES_MODEL"),
            };
            let expected_code = match err_case {
                0 => ExitCode::from(EXIT_CODE_USAGE),
                1 | 3 => ExitCode::from(EXIT_CODE_RESUMABLE_STOP),
                5 => ExitCode::from(EXIT_CODE_IN_DOUBT),
                6 | 7 => ExitCode::from(EXIT_CODE_INTERRUPTED),
                _ => ExitCode::FAILURE,
            };
            let expected_stderr = format!("{}\n", format_cli_error(&app_err, format));
            let mut err_out = PropWriter::new(None, None);
            let mut err_buf = PropWriter::new(stderr_err, None);
            let actual_code = emit_cli_result(Err(app_err), format, &mut err_out, &mut err_buf);
            prop_assert_eq!(actual_code, expected_code);
            prop_assert!(err_out.buf.is_empty());
            if !stderr_broken {
                prop_assert_eq!(err_buf.buf, expected_stderr.into_bytes());
            }
        }
    }
}
