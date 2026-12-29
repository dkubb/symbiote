mod mpsc {
    mod sync_sender {
        mod stream_chunk {
            mod chunk_sender {
                mod send {
                    use symbiote_adapter_cli::{
                        ProcessSpawner as _, worker_log::test_support::full_queue,
                    };

                    #[test]
                    fn releases_a_blocked_sender_when_its_receiver_is_dropped() {
                        let text = "last";
                        let (mut runner, spec, reader) = full_queue(text);
                        let handle = runner.spawn(&spec).expect("scripted worker");

                        drop(handle);

                        assert_eq!(
                            reader.recv_timeout(std::time::Duration::from_secs(5)),
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
                        );
                    }
                }
            }
        }
    }
}
