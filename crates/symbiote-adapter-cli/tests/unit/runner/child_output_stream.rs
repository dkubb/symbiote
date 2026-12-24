use super::*;

mod from_reader {
    use super::*;

    #[test]
    fn reads_bounded_cursor_stream() {
        let reader = ChildOutputStream::from_reader(std::io::Cursor::new(b"cursor".to_vec()));
        assert!(reader.is_ok());
        if let Ok(stream) = reader {
            let mut slot = stream.into_slot();
            let deadline = Instant::now() + Duration::from_secs(5);
            while slot.poll("stdout") == Ok(false) {
                assert!(Instant::now() < deadline, "timed out reading cursor stream");
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(slot.into_bytes(), b"cursor");
        }
    }
}

mod ready {
    use super::*;

    #[test]
    fn buffers_within_limit_and_fails_closed_above_limit() {
        let ready = ChildOutputStream::ready(b"ok".to_vec());
        assert!(format!("{ready:?}").contains("buffered_bytes: 2"));

        // Exact MAX_PROCESS_OUTPUT_BYTES succeeds.
        let exact_ready = ChildOutputStream::ready(vec![b'a'; MAX_PROCESS_OUTPUT_BYTES]);
        assert!(format!("{exact_ready:?}").contains("has_error: false"));
        let mut exact_ready_slot = exact_ready.into_slot();
        assert_eq!(exact_ready_slot.poll("stdout"), Ok(true));
        assert_eq!(exact_ready_slot.into_bytes().len(), MAX_PROCESS_OUTPUT_BYTES);

        // Oversized ready stream fails closed without retaining oversized bytes.
        let over_ready = ChildOutputStream::ready(vec![b'a'; MAX_PROCESS_OUTPUT_BYTES + 1]);
        assert!(format!("{over_ready:?}").contains("has_error: true"));
        assert!(format!("{over_ready:?}").contains("buffered_bytes: 0"));
        let mut over_ready_slot = over_ready.into_slot();
        assert!(matches!(
            over_ready_slot.poll("stdout"),
            Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
        ));
    }
}

mod ready_error {
    use super::*;

    #[test]
    fn marks_stream_as_failed_with_detail() {
        let err = ChildOutputStream::ready_error("read boom");
        assert!(format!("{err:?}").contains("has_error: true"));
        let mut slot = err.into_slot();
        assert!(matches!(
            slot.poll("stderr"),
            Err(ProcessError::IoFailed(ref detail)) if detail.contains("read boom")
        ));
    }
}

mod paired {
    use super::*;

    #[test]
    fn enforces_max_output_bytes_across_paired_chunks() {
        // Paired sender exceeding MAX_PROCESS_OUTPUT_BYTES across chunks fails closed,
        // closes the receiver, and latches the error on repeated polls.
        let (tx, paired) = ChildOutputStream::paired();
        assert!(tx.send_bytes(vec![b'b'; MAX_PROCESS_OUTPUT_BYTES]));
        assert!(tx.send_bytes(vec![b'c']));
        let mut paired_slot = paired.into_slot();
        assert!(matches!(
            paired_slot.poll("stderr"),
            Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
        ));
        assert!(!tx.send_bytes(vec![b'd']));
        assert!(matches!(
            paired_slot.poll("stderr"),
            Err(ProcessError::IoFailed(ref detail)) if detail.contains("byte limit")
        ));
    }
}

#[test]
fn covers_bounded_stream_reader_and_stdin_slot_error_branches() {
    use std::collections::VecDeque;
    use std::io;
    use std::sync::mpsc;

    use super::super::{StreamChunk, StreamSlot, StreamSlots, read_bounded_stream_chunks};

    struct ScriptedRead {
        steps: VecDeque<io::Result<Vec<u8>>>,
    }

    impl io::Read for ScriptedRead {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.steps.pop_front() {
                Some(Ok(data)) => {
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    Ok(n)
                }
                Some(Err(err)) => Err(err),
                None => Ok(0),
            }
        }
    }

    let (tx1, rx1) = mpsc::channel::<StreamChunk>();
    read_bounded_stream_chunks(
        ScriptedRead {
            steps: VecDeque::from([
                Err(io::Error::new(io::ErrorKind::Interrupted, "retry")),
                Ok(b"hi".to_vec()),
            ]),
        },
        16,
        &tx1,
    );
    assert!(matches!(rx1.try_recv(), Ok(StreamChunk::Data(ref b)) if b == b"hi"));
    assert!(matches!(rx1.try_recv(), Ok(StreamChunk::Eof)));

    let (tx2, rx2) = mpsc::channel::<StreamChunk>();
    read_bounded_stream_chunks(
        ScriptedRead { steps: VecDeque::from([Ok(b"12345".to_vec())]) },
        4,
        &tx2,
    );
    assert!(
        matches!(rx2.try_recv(), Ok(StreamChunk::Err(ref e)) if e.kind() == io::ErrorKind::InvalidData)
    );

    let (tx3, rx3) = mpsc::channel::<StreamChunk>();
    drop(rx3);
    read_bounded_stream_chunks(
        ScriptedRead { steps: VecDeque::from([Ok(b"drop".to_vec())]) },
        16,
        &tx3,
    );

    let (tx4, rx4) = mpsc::channel::<StreamChunk>();
    read_bounded_stream_chunks(
        ScriptedRead { steps: VecDeque::from([Err(io::Error::other("read-fail"))]) },
        16,
        &tx4,
    );
    assert!(matches!(rx4.try_recv(), Ok(StreamChunk::Err(_))));

    let mut slots_bp = StreamSlots {
        stdin: Some(StreamSlot::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "bp")))),
        stdout: None,
        stderr: None,
    };
    assert!(matches!(slots_bp.poll_all(), Ok(status) if status.all_ready()));

    let (stx, srx) = mpsc::sync_channel::<io::Result<()>>(1);
    drop(stx.send(Err(io::Error::other("write-fail"))));
    let mut slots_err = StreamSlots {
        stdin: Some(StreamSlot::Pending { rx: srx, _wanted: None }),
        stdout: None,
        stderr: None,
    };
    assert!(matches!(slots_err.poll_all(), Err(ProcessError::IoFailed(_))));

    let (dtx, drx) = mpsc::sync_channel::<io::Result<()>>(1);
    drop(dtx);
    let mut slots_disc = StreamSlots {
        stdin: Some(StreamSlot::Pending { rx: drx, _wanted: None }),
        stdout: None,
        stderr: None,
    };
    assert!(matches!(slots_disc.poll_all(), Err(ProcessError::IoFailed(_))));
}

#[test]
fn outputs_are_ready_only_after_both_streams_ended() {
    use std::sync::mpsc;

    use super::super::{OutputStreamSlot, StreamChunk, StreamSlots};

    for stderr_ends_first in [false, true] {
        let (stdout_tx, stdout_rx) = mpsc::channel::<StreamChunk>();
        let (stderr_tx, stderr_rx) = mpsc::channel::<StreamChunk>();
        let mut slots = StreamSlots {
            stdin: None,
            stdout: Some(OutputStreamSlot::pending(stdout_rx)),
            stderr: Some(OutputStreamSlot::pending(stderr_rx)),
        };
        let mut senders = [stdout_tx, stderr_tx];
        if stderr_ends_first {
            senders.reverse();
        }

        assert!(matches!(slots.poll_all(), Ok(status) if !status.all_ready()));
        assert!(senders[0].send(StreamChunk::Eof).is_ok());
        assert!(matches!(slots.poll_all(), Ok(status) if !status.all_ready()));
        assert!(senders[1].send(StreamChunk::Eof).is_ok());
        assert!(matches!(slots.poll_all(), Ok(status) if status.all_ready()));
    }
}
