use std::fs;
use std::io::{self, Read};
use std::num::NonZeroU32;
use std::os::unix::process::ExitStatusExt;
use std::process::{ExitStatus, Output};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread;
use std::time::Duration;

use super::{
    CapturedStream, ChildProcess, Cleanup, DEFAULT_POLL_INTERVAL, EndMarker, NullStdinCommand,
    OUTPUT_TAIL_BYTES, PROCESS_SCAN_LIMIT, captured_output, check_signals, confirm_reaped,
    finish_capture, merge_cleanup_results, output_tail, poll_until, read_pipe, run_system_helper,
    signal_processes, terminate_descendants, wait_child_with_timeout_inner,
};
use crate::domain::GateKind;
use crate::tests::TestTempDir;

pub(super) fn check_process_scans(root: u32) {
    let child = root + 1;
    let grandchild = root + 2;
    let late_child = root + 3;
    let first = format!(
        "{grandchild} {child}\n0 {root}\n\nword {root}\n{child}\n{child} bad\n{child} {root}\n"
    );
    let second = format!("{late_child} {grandchild}\n{child} {root}\n{grandchild} {child}\n");
    let (result, signals, remaining) =
        observe_scans(root, vec![first, second.clone(), second, String::new()]);
    assert_eq!(result, Ok(()));
    assert_eq!(remaining, 1);
    assert_eq!(
        signals,
        [
            ("STOP".to_owned(), vec![root]),
            ("STOP".to_owned(), vec![child, grandchild]),
            ("STOP".to_owned(), vec![late_child]),
            ("KILL".to_owned(), vec![child, grandchild, late_child]),
        ]
    );

    let extra_scans = (1..=PROCESS_SCAN_LIMIT + 1)
        .map(|offset| format!("{} {root}\n", root as usize + offset))
        .collect();
    let (result, signals, remaining) = observe_scans(root, extra_scans);
    assert_eq!(
        result,
        Err(format!(
            "Descendant processes may still be running.\nprocess tree still growing after {PROCESS_SCAN_LIMIT} scans"
        ))
    );
    assert_eq!(remaining, 1);
    assert_eq!(
        signals.last().map(|(name, pids)| (name.as_str(), pids.len())),
        Some(("KILL", PROCESS_SCAN_LIMIT))
    );

    let mut signals = Vec::new();
    let mut tables =
        [Ok(snapshot(format!("{child} {root}\n"), 0)), Err("scan timed out".to_owned())]
            .into_iter();
    let result = terminate_descendants(
        root,
        &mut || tables.next().expect("at most two scans"),
        &mut |signal, pids| {
            signals.push((signal.to_owned(), pids.to_vec()));
            if signal == "KILL" { Err("/bin/kill timed out".to_owned()) } else { Ok(()) }
        },
    );
    assert_eq!(
        result.unwrap_err(),
        "Descendant processes may still be running.\n/bin/ps failed: scan timed out\n/bin/kill timed out"
    );
    assert_eq!(
        signals,
        [
            ("STOP".to_owned(), vec![root]),
            ("STOP".to_owned(), vec![child]),
            ("KILL".to_owned(), vec![child]),
        ]
    );

    let mut signals = Vec::new();
    let result = terminate_descendants(
        root,
        &mut || Ok(snapshot(format!("{child} {root}\n"), 1)),
        &mut |signal, pids| {
            signals.push((signal.to_owned(), pids.to_vec()));
            Ok(())
        },
    );
    assert!(result.is_err_and(|err| {
        err.contains("Descendant processes may still be running.\n/bin/ps failed: exited with exit status: 1")
    }));
    assert_eq!(signals, [("STOP".to_owned(), vec![root])]);

    // This PID is outside the kernel PID range. The helper exits unsuccessfully.
    assert_eq!(signal_processes("KILL", &[i32::MAX.unsigned_abs()]), Ok(()));
    check_signal_responses(root, child);
    check_reaping();
}

fn check_signal_responses(root: u32, child: u32) {
    let gone = format!("kill: {root}: No such process\n");
    let refused = format!("kill: {child}: Operation not permitted");
    let success = ExitStatus::from_raw(0);
    let failure = ExitStatus::from_raw(1 << 8);
    let signaled = ExitStatus::from_raw(15);
    let answer = |status, stderr: &str| {
        check_signals(&Output { status, stdout: Vec::new(), stderr: stderr.as_bytes().to_vec() })
    };
    assert_eq!(answer(success, ""), Ok(()));
    assert_eq!(answer(success, &gone), Ok(()));
    assert_eq!(answer(failure, &gone.repeat(2)), Ok(()));
    for (status, stderr) in [(failure, ""), (signaled, ""), (signaled, gone.as_str())] {
        assert_eq!(answer(status, stderr), Err(format!("/bin/kill failed: {status}")));
    }
    let complaints = format!("{gone}{refused}\nsecond error");
    for status in [success, failure, signaled] {
        assert_eq!(answer(status, &complaints), Err(format!("/bin/kill failed: {refused}")));
    }
    assert_eq!(
        answer(success, &format!("{gone}\n{refused}")),
        Err("/bin/kill failed: empty stderr line".to_owned())
    );
}

fn check_reaping() {
    struct CleanupProbe {
        wait_error: Option<io::Error>,
        cleanup_error: Option<String>,
    }

    impl ChildProcess for CleanupProbe {
        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            self.wait_error.take().map_or(Ok(None), Err)
        }

        fn kill_and_reap(&mut self) -> Result<(), String> {
            self.cleanup_error.take().map_or(Ok(()), Err)
        }
    }

    let mut waits = [None, Some(ExitStatus::from_raw(15))].into_iter();
    assert_eq!(confirm_reaped(Duration::from_secs(1), &mut || Ok(waits.next().unwrap())), Ok(()));
    assert_eq!(waits.len(), 0);

    let wait_error = "Child process may still be running. Wait failed: no wait result";
    assert_eq!(
        confirm_reaped(Duration::ZERO, &mut || Err(io::Error::other("no wait result"))),
        Err(wait_error.to_owned())
    );
    let reap_timeout = "Child process may still be running. Wait exceeded 0s.";
    let reap_result = confirm_reaped(Duration::ZERO, &mut || Ok(None));
    assert_eq!(reap_result, Err(reap_timeout.to_owned()));

    let scan_error = Err("scan failed".to_owned());
    assert_eq!(merge_cleanup_results(Ok(()), Ok(())), Ok(()));
    assert_eq!(merge_cleanup_results(scan_error.clone(), Ok(())), scan_error);
    assert_eq!(merge_cleanup_results(Ok(()), reap_result.clone()), reap_result);
    assert_eq!(
        merge_cleanup_results(scan_error, reap_result),
        Err(format!("scan failed\n{reap_timeout}"))
    );

    let mut child = CleanupProbe { wait_error: None, cleanup_error: Some(reap_timeout.to_owned()) };
    assert_eq!(
        wait_child_with_timeout_inner(&mut child, "program", Duration::ZERO, Duration::ZERO),
        Err(format!("time limit reached: `program` did not end within 0s\n{reap_timeout}"))
    );
    let mut child =
        CleanupProbe { wait_error: Some(io::Error::other("wait failed")), cleanup_error: None };
    assert_eq!(
        wait_child_with_timeout_inner(&mut child, "program", Duration::ZERO, Duration::ZERO),
        Err("failed while waiting for `program`: wait failed".to_owned())
    );
}

fn snapshot(table: String, exit_code: i32) -> Output {
    Output {
        status: ExitStatus::from_raw(exit_code << 8),
        stdout: table.into_bytes(),
        stderr: Vec::new(),
    }
}

type Signals = Vec<(String, Vec<u32>)>;

fn observe_scans(root: u32, tables: Vec<String>) -> (Result<(), String>, Signals, usize) {
    let mut tables = tables.into_iter();
    let mut signals = Vec::new();
    let result = terminate_descendants(
        root,
        &mut || tables.next().map(|table| snapshot(table, 0)).ok_or_else(|| "no table".to_owned()),
        &mut |signal, pids| {
            signals.push((signal.to_owned(), pids.to_vec()));
            Ok(())
        },
    );
    (result, signals, tables.len())
}

pub(super) fn check_tree_timeout() -> Result<(), String> {
    let dir = TestTempDir::new("tree-timeout")?;
    let result = NullStdinCommand::new("/bin/sh", GateKind::LocalHelper)
        .current_dir(&dir.path)
        .args([
            "-c",
            "/bin/sh -c '/bin/sleep 60 & echo $! > grandchild; wait' & echo $! > child; wait",
        ])
        .run_status_with_timeout("spawn process tree", Duration::from_secs(5));
    let probes = ["grandchild", "child"].map(|file| {
        let pid =
            fs::read_to_string(dir.path.join(file)).map_err(|err| format!("{file}: {err}"))?;
        let pid = pid
            .trim()
            .parse::<NonZeroU32>()
            .map_err(|err| format!("{file}: expected a positive PID: {err}"))?;
        let pid = pid.to_string();
        let mut stat = String::new();
        let result = poll_until(Duration::from_secs(10), DEFAULT_POLL_INTERVAL, &mut || {
            match run_system_helper("/bin/ps", ["-p", &pid, "-o", "stat="]) {
                Ok(output) => {
                    stat = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                    if stat.is_empty() && !output.stderr.is_empty() {
                        return Some(Err(format!(
                            "/bin/ps failed: {}",
                            String::from_utf8_lossy(&output.stderr)
                        )));
                    }
                    // A killed orphan can remain a zombie until its new parent reaps it.
                    (stat.is_empty() || stat.starts_with('Z')).then_some(Ok(()))
                }
                Err(err) => Some(Err(err)),
            }
        });
        // Clean up surviving test processes even when the probe fails in a sandbox.
        drop(run_system_helper("/bin/kill", ["-s", "KILL", "--", &pid]));
        result.unwrap_or_else(|| Err(format!("{file} {pid} is still alive: {stat}")))
    });
    assert!(
        result.as_ref().is_err_and(|err| {
            !err.contains("may still be running")
                && err
                    .lines()
                    .next()
                    .is_some_and(|line| line.ends_with("did not end within 5s and was terminated"))
        }),
        "unexpected process tree timeout result: {result:?}"
    );
    for probe in probes {
        probe?;
    }
    Ok(())
}

pub(super) fn check_output_limits(marker: &str) -> Result<(), String> {
    let helper = NullStdinCommand::new("/bin/sleep", GateKind::LocalHelper).arg("60").run_captured(
        "spawn helper",
        Duration::from_secs(1),
        Cleanup::Direct,
    );
    assert!(helper.is_err_and(|err| err.contains("did not end within 1s")));

    let timeout = NullStdinCommand::new("/bin/sh", GateKind::LocalHelper)
        .args([
            "-c",
            "printf '%070000dout-%s' 0 \"$1\"; printf '%070000derr-%s' 0 \"$1\" >&2; exec /bin/sleep 60",
            "sh",
            marker,
        ])
        .run_output_with_timeout("spawn output producer", Duration::from_secs(5));
    let err = timeout.expect_err("the producer must time out");
    let (label, streams) = err.split_once("\nstdout:\n").ok_or("missing stdout")?;
    let (stdout, stderr) = streams.split_once("\nstderr:\n").ok_or("missing stderr")?;
    assert!(
        label
            .lines()
            .next()
            .is_some_and(|line| line.ends_with("did not end within 5s and was terminated"))
    );
    let padding = "0".repeat(OUTPUT_TAIL_BYTES - "out-".len() - marker.len());
    assert_eq!(stdout, format!("{padding}out-{marker}"));
    assert_eq!(stderr, format!("{padding}err-{marker}"));

    let tail = output_tail(&vec![0xff; OUTPUT_TAIL_BYTES]);
    assert!(tail.len() <= OUTPUT_TAIL_BYTES);
    assert!(tail.ends_with(char::REPLACEMENT_CHARACTER));

    for cleanup in [Cleanup::Tree, Cleanup::Direct] {
        let output = capture_with_background_writer(marker, cleanup)??;
        assert!(output.status.success());
        assert_eq!(output.stdout, format!("out-{marker}").as_bytes());
        assert_eq!(output.stderr, format!("err-{marker}").as_bytes());
    }
    Ok(())
}

fn capture_with_background_writer(
    marker: &str,
    cleanup: Cleanup,
) -> Result<Result<Output, String>, String> {
    let dir = TestTempDir::new("background-writer")?;
    let command =
        NullStdinCommand::new("/bin/sh", GateKind::LocalHelper).current_dir(&dir.path).args([
            "-c",
            "/bin/sleep 60 & echo $! > writer; printf 'out-%s' \"$1\"; printf 'err-%s' \"$1\" >&2",
            "sh",
            marker,
        ]);
    let (tx, rx) = mpsc::channel();
    let result = thread::scope(|scope| {
        scope.spawn(move || {
            let result = command.run_captured(
                "spawn program with background writer",
                Duration::from_secs(30),
                cleanup,
            );
            drop(tx.send(result));
        });
        rx.recv_timeout(Duration::from_secs(20)).map_err(|err| err.to_string())
    });
    // The PID is available for cleanup even if capture timed out or lost stdout.
    let pid = fs::read_to_string(dir.path.join("writer")).map_err(|err| err.to_string())?;
    drop(run_system_helper("/bin/kill", ["-s", "KILL", "--", pid.trim()]));
    result
}

pub(super) fn check_large_output() -> Result<(), String> {
    let output = NullStdinCommand::new("/bin/sh", GateKind::LocalHelper)
        .args(["-ec", "/bin/dd if=/dev/zero bs=1048576 count=20 >/dev/stdout 2>/dev/null; /bin/dd if=/dev/zero bs=1048576 count=20 >/dev/stderr 2>/dev/null"])
        .run_output_with_timeout("spawn large output producer", Duration::from_secs(60))?;
    assert!(output.status.success());
    for bytes in [&output.stdout, &output.stderr] {
        assert_eq!(bytes.len(), 20 * 1024 * 1024);
        assert!(bytes.iter().all(|&byte| byte == 0));
    }
    Ok(())
}

pub(super) fn check_reader_errors(byte: u8) {
    struct InterruptedReader(usize);

    impl io::Read for InterruptedReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            self.0 += 1;
            let kind =
                if self.0 == 1 { io::ErrorKind::Interrupted } else { io::ErrorKind::BrokenPipe };
            Err(kind.into())
        }
    }

    let marker: EndMarker = *b"the end!";
    assert!(!read_pipe(&mut [byte].as_slice(), &Weak::new(), marker));
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let mut reader = InterruptedReader(0);
    let buffer = Arc::downgrade(&bytes);
    assert!(!read_pipe(&mut reader, &buffer, marker));
    assert_eq!(reader.0, 2);
    assert!(!read_pipe(&mut b"early EOF".as_slice(), &buffer, marker));
    assert_eq!(*bytes.lock().unwrap(), b"early EOF");
    bytes.lock().unwrap().clear();

    let head = [&[byte][..], &marker[..7]].concat();
    let tail = [&marker[7..], b"bytes after the marker"].concat();
    assert!(read_pipe(&mut head.as_slice().chain(tail.as_slice()), &buffer, marker));
    assert_eq!(*bytes.lock().unwrap(), [byte]);

    let stalled_capture = || {
        let (_reading, readers) = mpsc::channel();
        let streams = [
            CapturedStream {
                bytes: Arc::new(Mutex::new(b"partial".to_vec())),
                reached_marker: Arc::new(AtomicBool::new(false)),
            },
            CapturedStream {
                bytes: Arc::new(Mutex::new(b"complete".to_vec())),
                reached_marker: Arc::new(AtomicBool::new(true)),
            },
        ];
        finish_capture(streams, &readers, Duration::ZERO)
    };
    let streams = stalled_capture();
    assert_eq!(streams, [(b"partial".to_vec(), false), (b"complete".to_vec(), true)]);
    assert_eq!(
        captured_output("program", Ok(ExitStatus::from_raw(101 << 8)), streams),
        Err("`program` exited with exit status: 101\n`program` output could not be read in full\nstdout:\npartial\nstderr:\ncomplete".to_owned())
    );
    let streams = stalled_capture();
    assert_eq!(
        captured_output("program", Err("time limit reached".to_owned()), streams),
        Err("time limit reached\n`program` output could not be read in full\nstdout:\npartial\nstderr:\ncomplete".to_owned())
    );
}
