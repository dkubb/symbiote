use super::*;

mod new {
    use super::*;

    #[test]
    fn wraps_runner_with_system_clock() {
        let fake = FakeProcessRunner::new();
        let spawner = ThreadedProcessSpawner::new(fake);
        assert_eq!(spawner.runner().recorded(), []);
    }
}

mod with_clock {
    use super::*;

    #[test]
    fn deducts_worker_scheduling_budget_from_injected_clock() {
        let clock = Arc::new(ManualClock::new());
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("ok");
        let spawner = ThreadedProcessSpawner::with_clock(fake, Arc::clone(&clock));
        assert_eq!(spawner.clock().now(), MonotonicInstant::ZERO);
    }
}

mod runner {
    use super::*;

    #[test]
    fn borrows_underlying_runner() {
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("borrowed");
        let spawner = ThreadedProcessSpawner::new(fake);
        assert_eq!(spawner.runner().recorded(), []);
    }
}

mod runner_mut {
    use super::*;

    #[test]
    fn mutably_borrows_underlying_runner() {
        let mut spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
        spawner.runner_mut().push_stdout("mutated");
        let checked = sample_spec("cli", &[], "").map(|spec| {
            let launched = spawner.spawn(&spec);
            assert!(launched.is_ok());
            if let Ok(mut handle) = launched {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("mutated"));
            }
        });
        assert_eq!(checked, Some(()));
    }
}

mod clock {
    use super::*;

    #[test]
    fn borrows_injected_clock() {
        let clock = Arc::new(ManualClock::new());
        let _ = clock.advance_millis(42);
        let spawner =
            ThreadedProcessSpawner::with_clock(FakeProcessRunner::new(), Arc::clone(&clock));
        assert_eq!(spawner.clock().now(), MonotonicInstant::from_millis(42));
    }
}

#[path = "threaded_process_spawner_spawner.rs"]
mod process_spawner;

#[derive(Clone)]
struct BarrierRunner {
    barrier: Arc<Barrier>,
    gate_rx: Arc<Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
    recorded: Arc<Mutex<Vec<String>>>,
}

impl ProcessRunner for BarrierRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        if let Ok(mut guard) = self.recorded.lock() {
            guard.push(spec.program.as_str().to_owned());
        }
        let _ = self.barrier.wait();
        if let Ok(guard) = self.gate_rx.lock()
            && let Some(rx) = guard.as_ref()
        {
            let _ = rx.recv();
        }
        Ok(ProcessOutput::new(ProcessExit::SUCCESS, spec.stdin.as_str().to_owned(), String::new()))
    }
}

#[test]
fn runs_two_commands_concurrently_stays_non_blocking_and_supports_kill() {
    let barrier = Arc::new(Barrier::new(2));
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let runner = BarrierRunner {
        barrier,
        gate_rx: Arc::new(Mutex::new(Some(gate_rx))),
        recorded: Arc::clone(&recorded),
    };

    let mut spawner = ThreadedProcessSpawner::new(runner);
    let _ = spawner.runner();
    let _ = spawner.runner_mut();

    let checked = sample_spec("cli-a", &[], "payload-a")
        .zip(sample_spec("cli-b", &[], "payload-b"))
        .map(|(spec_a, spec_b)| {
            let h1 = spawner.spawn(&spec_a);
            let h2 = spawner.spawn(&spec_b);
            assert!(h1.is_ok());
            assert!(h2.is_ok());

            if let (Ok(mut handle_a), Ok(mut handle_b)) = (h1, h2) {
                assert!(!handle_a.is_cancelled());
                // Both threads are still gated until we release gate_tx.
                assert_eq!(handle_a.try_wait(), Ok(None));
                assert_eq!(handle_b.try_wait(), Ok(None));

                // Release the gate so both threads can complete after passing the barrier.
                drop(gate_tx);

                let out_a = poll_until_done(&mut handle_a, Duration::from_secs(5));
                let out_b = poll_until_done(&mut handle_b, Duration::from_secs(5));
                assert_eq!(out_a.as_ref().map(|o| o.stdout.as_str()), Ok("payload-a"));
                assert_eq!(out_b.as_ref().map(|o| o.stdout.as_str()), Ok("payload-b"));
                assert!(handle_a.try_wait().is_err());
            }

            // Verify kill marks handle cancelled and only confirms stopped once
            // the worker thread has actually exited.
            let mut single_spawner = ThreadedProcessSpawner::new(FakeProcessRunner::new());
            if let Ok(mut handle) = single_spawner.spawn(&spec_a) {
                let deadline = Instant::now() + Duration::from_secs(5);
                while handle.kill().is_err() {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for cancelled worker thread to exit"
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                assert!(handle.is_cancelled());
                assert!(handle.poll_stop_status().is_confirmed());
                assert!(handle.try_wait().is_err());
                assert!(handle.retain_resource(Box::new(42u8)).is_some());
            }
        });
    assert_eq!(checked, Some(()));
    assert_eq!(recorded.lock().map(|g| g.len()).ok(), Some(2));
}

#[test]
fn advances_fake_process_runner_queue_and_records_specs_without_aliasing_clones() {
    let mut base_fake = FakeProcessRunner::new();
    base_fake.push_stdout("A");
    base_fake.push_stdout("B");
    let mut sync_clone = base_fake.clone();

    let mut spawner = ThreadedProcessSpawner::new(base_fake);
    let checked = sample_spec("cli-1", &[], "first").zip(sample_spec("cli-2", &[], "second")).map(
        |(spec_1, spec_2)| {
            if let Ok(mut handle_1) = spawner.spawn(&spec_1) {
                assert_eq!(
                    poll_until_done(&mut handle_1, Duration::from_secs(5))
                        .as_ref()
                        .map(|o| o.stdout.as_str()),
                    Ok("A")
                );
            }
            if let Ok(mut handle_2) = spawner.spawn(&spec_2) {
                assert_eq!(
                    poll_until_done(&mut handle_2, Duration::from_secs(5))
                        .as_ref()
                        .map(|o| o.stdout.as_str()),
                    Ok("B")
                );
            }
            assert_eq!(spawner.runner().remaining(), 0);
            assert_eq!(spawner.runner().recorded(), &[spec_1.clone(), spec_2.clone()]);

            // Deep-copied clone remains completely independent of the threaded spawner.
            assert_eq!(sync_clone.remaining(), 2);
            assert_eq!(sync_clone.recorded(), &[]);
            assert_eq!(sync_clone.run(&spec_1).as_ref().map(|o| o.stdout.as_str()), Ok("A"));
            assert_eq!(sync_clone.run(&spec_2).as_ref().map(|o| o.stdout.as_str()), Ok("B"));
        },
    );
    assert_eq!(checked, Some(()));
}

#[test]
fn shares_scripted_queue_and_recorded_specs_through_shared_runner() {
    let mut fake = FakeProcessRunner::new();
    fake.push_stdout("first-out");
    fake.push_stdout("second-out");
    let shared = super::super::SharedProcessRunner::new(fake);
    let mut spawner = ThreadedProcessSpawner::new(shared.clone());

    let checked = sample_spec("cli-1", &[], "a").zip(sample_spec("cli-2", &[], "b")).map(
        |(spec_1, spec_2)| {
            let h1 = spawner.spawn(&spec_1);
            let h2 = spawner.spawn(&spec_2);
            assert!(h1.is_ok());
            assert!(h2.is_ok());
            if let (Ok(mut handle_1), Ok(mut handle_2)) = (h1, h2) {
                let out_1 = poll_until_done(&mut handle_1, Duration::from_secs(5));
                let out_2 = poll_until_done(&mut handle_2, Duration::from_secs(5));
                let mut stdouts =
                    vec![out_1.map_or_default(|o| o.stdout), out_2.map_or_default(|o| o.stdout)];
                stdouts.sort();
                assert_eq!(stdouts, vec!["first-out".to_owned(), "second-out".to_owned()]);
            }
        },
    );
    assert_eq!(checked, Some(()));
    assert_eq!(shared.inspect(FakeProcessRunner::remaining), Ok(0));
    assert_eq!(shared.inspect(|runner| runner.recorded().len()), Ok(2));
}

#[test]
fn returns_io_failed_when_shared_runner_lock_is_poisoned() {
    let shared = super::super::SharedProcessRunner::new(FakeProcessRunner::new());
    let poison_ref = shared.clone();
    drop(
        thread::spawn(move || {
            drop(poison_ref.inspect(|runner| {
                assert_eq!(runner.remaining(), usize::MAX);
            }));
        })
        .join(),
    );

    let mut shared_runner = shared;
    let checked = sample_spec("cli-poison", &[], "").map(|spec| {
        assert!(matches!(
            shared_runner.inspect(FakeProcessRunner::remaining),
            Err(ProcessError::IoFailed(ref detail)) if detail.contains("poisoned")
        ));
        assert!(matches!(
            shared_runner.run(&spec),
            Err(ProcessError::IoFailed(ref detail)) if detail.contains("poisoned")
        ));
        let not_cancelled = std::sync::atomic::AtomicBool::new(false);
        assert!(matches!(
            shared_runner.run_cancellable(&spec, &not_cancelled),
            Err(ProcessError::IoFailed(ref detail)) if detail.contains("poisoned")
        ));
    });
    assert_eq!(checked, Some(()));
}

struct GatedSharedRunner {
    inner: FakeProcessRunner,
    gate: Option<(std::sync::mpsc::SyncSender<()>, std::sync::mpsc::Receiver<()>)>,
}

impl ProcessRunner for GatedSharedRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        if let Some((entered_tx, release_rx)) = self.gate.take() {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        }
        self.inner.run(spec)
    }
}

#[test]
fn cancelled_work_waiting_on_shared_mutex_never_executes_after_unlock() {
    use std::sync::mpsc;

    let mut fake = FakeProcessRunner::new();
    fake.push_stdout("blocker-response");
    fake.push_stdout("first-response");
    fake.push_stdout("second-response");
    let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
    let (after_pre_lock_tx, after_pre_lock_rx) = mpsc::sync_channel::<()>(1);
    let shared = super::super::SharedProcessRunner::new(GatedSharedRunner {
        inner: fake,
        gate: Some((entered_tx, release_rx)),
    });
    let mut spawner = ThreadedProcessSpawner::new(shared.clone());

    let checked = sample_spec("cli-blocker", &[], "hold")
        .zip(sample_spec("cli-cancelled", &[], "skip"))
        .zip(sample_spec("cli-live", &[], "run"))
        .map(|((blocker_spec, cancelled_spec), live_spec)| {
            let blocker_handle = spawner.spawn(&blocker_spec);
            assert!(blocker_handle.is_ok());
            assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

            // Install deterministic post-pre-lock-check signal before spawning the waiter.
            shared.set_after_pre_lock_signal(after_pre_lock_tx);
            let cancelled_handle = spawner.spawn(&cancelled_spec);
            assert!(cancelled_handle.is_ok());
            // Waiter has definitely passed the pre-lock cancellation check and is entering mutex.lock().
            assert_eq!(after_pre_lock_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

            if let (Ok(mut blocker), Ok(mut cancelled)) = (blocker_handle, cancelled_handle) {
                assert!(blocker.kill().is_err());
                assert!(blocker.is_cancelled());
                assert_eq!(
                    blocker.poll_stop_status(),
                    super::super::ProcessStopStatus::StillRunning
                );
                // Cancel the waiter while blocked on the mutex; blocker still holds lock so it stays StillRunning.
                assert!(cancelled.kill().is_err());
                assert!(cancelled.is_cancelled());
                assert_eq!(
                    cancelled.poll_stop_status(),
                    super::super::ProcessStopStatus::StillRunning
                );

                let _ = release_tx.send(());

                let deadline = Instant::now() + Duration::from_secs(5);
                while !blocker.poll_stop_status().is_confirmed() {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(blocker.kill(), Ok(()));

                while !cancelled.poll_stop_status().is_confirmed() {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(cancelled.kill(), Ok(()));
            } else {
                let _ = release_tx.send(());
            }

            let live_handle = spawner.spawn(&live_spec);
            assert!(live_handle.is_ok());
            if let Ok(mut handle) = live_handle {
                let out = poll_until_done(&mut handle, Duration::from_secs(5));
                assert_eq!(out.as_ref().map(|o| o.stdout.as_str()), Ok("first-response"));
            }

            assert_eq!(
                shared.inspect(|locked| {
                    (locked.inner.recorded().to_vec(), locked.inner.remaining())
                }),
                Ok((vec![blocker_spec, live_spec], 1))
            );
        });
    assert_eq!(checked, Some(()));
}

struct DropGate {
    entered_tx: std::sync::mpsc::SyncSender<()>,
    release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl Drop for DropGate {
    fn drop(&mut self) {
        let _ = self.entered_tx.send(());
        if let Ok(mut guard) = self.release_rx.lock()
            && let Some(rx) = guard.take()
        {
            let _ = rx.recv();
        }
    }
}

#[derive(Clone)]
struct DropBlockingRunner {
    run_entered_tx: Option<std::sync::mpsc::SyncSender<()>>,
    return_output: Option<ProcessOutput>,
    _drop_gate: Option<Arc<DropGate>>,
    pending_gate: Arc<Mutex<Option<DropGate>>>,
}

impl ProcessRunner for DropBlockingRunner {
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        Err(ProcessError::NoScriptedResponse)
    }

    fn prepare_threaded(&mut self, _spec: &CommandSpec) -> Self {
        let gate = self.pending_gate.lock().ok().and_then(|mut slot| slot.take()).map(Arc::new);
        Self {
            run_entered_tx: self.run_entered_tx.clone(),
            return_output: self.return_output.clone(),
            _drop_gate: gate,
            pending_gate: Arc::new(Mutex::new(None)),
        }
    }

    fn run_cancellable(
        &mut self,
        _spec: &CommandSpec,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        if let Some(tx) = self.run_entered_tx.take() {
            let _ = tx.send(());
        }
        if let Some(output) = self.return_output.clone() {
            return Ok(Some(output));
        }
        while !cancelled.load(std::sync::atomic::Ordering::Acquire) {
            thread::yield_now();
        }
        Ok(None)
    }
}

#[test]
fn threaded_handle_waits_for_drop_completion_on_early_cancel_return() {
    use std::sync::mpsc;

    let checked = sample_spec("cli-drop-cancel", &[], "").map(|cancel_spec| {
        let (run_tx, run_rx) = mpsc::sync_channel::<()>(1);
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let runner = DropBlockingRunner {
            run_entered_tx: Some(run_tx),
            return_output: None,
            _drop_gate: None,
            pending_gate: Arc::new(Mutex::new(Some(DropGate {
                entered_tx,
                release_rx: Mutex::new(Some(release_rx)),
            }))),
        };
        let mut spawner = ThreadedProcessSpawner::new(runner);
        let handle = spawner.spawn(&cancel_spec);
        assert!(handle.is_ok());
        if let Ok(mut h) = handle {
            assert_eq!(run_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            assert!(h.kill().is_err());
            assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::StillRunning);
            assert_eq!(h.try_wait(), Ok(None));
            let _ = release_tx.send(());
            let deadline = Instant::now() + Duration::from_secs(5);
            while !h.poll_stop_status().is_confirmed() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(h.kill(), Ok(()));
        }
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn threaded_handle_waits_for_drop_completion_on_normal_result() {
    use std::sync::mpsc;

    let checked = sample_spec("cli-drop-ok", &[], "").map(|ok_spec| {
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let expected =
            ProcessOutput::new(ProcessExit::SUCCESS, "after-drop".to_owned(), String::new());
        let runner = DropBlockingRunner {
            run_entered_tx: None,
            return_output: Some(expected.clone()),
            _drop_gate: None,
            pending_gate: Arc::new(Mutex::new(Some(DropGate {
                entered_tx,
                release_rx: Mutex::new(Some(release_rx)),
            }))),
        };
        let mut spawner = ThreadedProcessSpawner::new(runner);
        let handle = spawner.spawn(&ok_spec);
        assert!(handle.is_ok());
        if let Ok(mut h) = handle {
            assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            assert_eq!(h.try_wait(), Ok(None));
            assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::StillRunning);
            let _ = release_tx.send(());
            let result = poll_until_done(&mut h, Duration::from_secs(5));
            assert_eq!(result, Ok(expected));
        }
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn threaded_handle_poll_stays_nonblocking_during_tls_teardown() {
    use std::cell::RefCell;
    use std::sync::mpsc;

    thread_local! {
        static TLS_DROP_GATE: RefCell<Option<DropGate>> = const { RefCell::new(None) };
    }

    #[derive(Clone)]
    struct TlsDropBlockingRunner {
        pending_gate: Arc<Mutex<Option<DropGate>>>,
        output: ProcessOutput,
    }

    impl ProcessRunner for TlsDropBlockingRunner {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            if let Some(gate) = self.pending_gate.lock().ok().and_then(|mut s| s.take()) {
                TLS_DROP_GATE.with(|slot| {
                    *slot.borrow_mut() = Some(gate);
                });
            }
            Ok(self.output.clone())
        }
    }

    // Also cover reaper early-exit path when the worker-handle channel closes unsent.
    let (dropped_tx, closed_rx) = mpsc::sync_channel::<thread::JoinHandle<()>>(1);
    let (unused_exited_tx, unused_exited_rx) = mpsc::sync_channel::<()>(1);
    drop(dropped_tx);
    super::super::reap_joined_worker(&closed_rx, &unused_exited_tx);
    assert!(unused_exited_rx.try_recv().is_err());

    let checked = sample_spec("cli-tls-drop", &[], "").map(|spec| {
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let expected =
            ProcessOutput::new(ProcessExit::SUCCESS, "after-tls-drop".to_owned(), String::new());
        let runner = TlsDropBlockingRunner {
            pending_gate: Arc::new(Mutex::new(Some(DropGate {
                entered_tx,
                release_rx: Mutex::new(Some(release_rx)),
            }))),
            output: expected.clone(),
        };
        let mut spawner = ThreadedProcessSpawner::new(runner);
        let handle = spawner.spawn(&spec);
        assert!(handle.is_ok());
        if let Ok(mut h) = handle {
            // Wait until the worker closure has already returned and entered TLS teardown.
            assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            // Polling from the same thread that owns release_tx MUST stay nonblocking.
            assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::StillRunning);
            assert_eq!(h.try_wait(), Ok(None));
            assert!(h.kill().is_err());
            let _ = release_tx.send(());
            let deadline = Instant::now() + Duration::from_secs(5);
            while !h.poll_stop_status().is_confirmed() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(h.kill(), Ok(()));
        }
    });
    assert_eq!(checked, Some(()));
}

#[derive(Clone)]
struct BudgetSpyRunner {
    prepare_delay_ms: u64,
    observed_budget_ms: Arc<std::sync::atomic::AtomicU64>,
}

impl ProcessRunner for BudgetSpyRunner {
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        Err(ProcessError::NoScriptedResponse)
    }

    fn prepare_threaded(&mut self, _spec: &CommandSpec) -> Self {
        if self.prepare_delay_ms > 0 {
            thread::sleep(Duration::from_millis(self.prepare_delay_ms));
        }
        self.clone()
    }

    fn run_with_budget(
        &mut self,
        _spec: &CommandSpec,
        _timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<ProcessOutput, ProcessError> {
        self.observed_budget_ms.store(budget_ms, std::sync::atomic::Ordering::Release);
        Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new()))
    }

    fn run_cancellable_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
        _cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.run_with_budget(spec, timeout, budget_ms).map(Some)
    }
}

#[test]
fn threaded_spawner_and_mutex_deduct_setup_and_lock_wait_from_budget() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    let checked = sample_spec("cli-budget", &[], "").map(|spec| {
        let limit = CliTimeoutSecs::const_new::<5>();

        // Case 1: Setup delay exhausts budget -> TimedOut without running.
        let observed_expired = Arc::new(AtomicU64::new(u64::MAX));
        let mut spawner_expired = ThreadedProcessSpawner::new(BudgetSpyRunner {
            prepare_delay_ms: 35,
            observed_budget_ms: Arc::clone(&observed_expired),
        });
        let handle = spawner_expired.spawn_with_budget(&spec, limit, 15);
        assert!(handle.is_ok());
        if let Ok(mut h) = handle {
            assert_eq!(
                poll_until_done(&mut h, Duration::from_secs(5)),
                Err(ProcessError::TimedOut { timeout: limit })
            );
        }
        assert_eq!(observed_expired.load(Ordering::Acquire), u64::MAX);

        // Case 2: Setup delay consumes part of budget -> inner sees reduced budget.
        let observed_reduced = Arc::new(AtomicU64::new(u64::MAX));
        let mut spawner_reduced = ThreadedProcessSpawner::new(BudgetSpyRunner {
            prepare_delay_ms: 35,
            observed_budget_ms: Arc::clone(&observed_reduced),
        });
        let handle2 = spawner_reduced.spawn_with_budget(&spec, limit, 500);
        assert!(handle2.is_ok());
        if let Ok(mut h) = handle2 {
            assert!(poll_until_done(&mut h, Duration::from_secs(5)).is_ok());
        }
        let seen = observed_reduced.load(Ordering::Acquire);
        assert!(seen > 0 && seen <= 475, "expected deducted budget, got {seen}");

        // Case 3: Mutex wait consumes budget deterministically via injected ManualClock.
        let observed_mutex = Arc::new(AtomicU64::new(u64::MAX));
        let clock = Arc::new(ManualClock::new());
        let shared = super::super::SharedProcessRunner::with_clock(
            BudgetSpyRunner {
                prepare_delay_ms: 0,
                observed_budget_ms: Arc::clone(&observed_mutex),
            },
            Arc::clone(&clock),
        );
        assert_eq!(shared.clock().now(), symbiote_runtime::MonotonicInstant::ZERO);
        let mut waiter = shared.clone();

        let hold_until_anchored =
            |runner: super::super::SharedProcessRunner<BudgetSpyRunner, Arc<ManualClock>>,
             clk: Arc<ManualClock>,
             advance_ms: u64| {
                let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel::<()>(1);
                let (anchored_tx, anchored_rx) = std::sync::mpsc::sync_channel::<()>(1);
                runner.set_after_pre_lock_signal(anchored_tx);
                let handle = thread::spawn(move || {
                    drop(runner.inspect(|_| {
                        let _ = locked_tx.send(());
                        assert_eq!(anchored_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                        let _ = clk.advance_millis(advance_ms);
                    }));
                });
                assert_eq!(locked_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                handle
            };

        let holder = hold_until_anchored(shared.clone(), Arc::clone(&clock), 60);
        assert_eq!(
            waiter.run_with_budget(&spec, limit, 15),
            Err(ProcessError::TimedOut { timeout: limit })
        );
        assert_eq!(observed_mutex.load(Ordering::Acquire), u64::MAX);
        drop(holder.join());

        let holder2 = hold_until_anchored(shared.clone(), Arc::clone(&clock), 60);
        let cancel = AtomicBool::new(false);
        assert_eq!(
            waiter.run_cancellable_with_budget(&spec, limit, 15, &cancel),
            Err(ProcessError::TimedOut { timeout: limit })
        );
        assert_eq!(observed_mutex.load(Ordering::Acquire), u64::MAX);
        drop(holder2.join());

        // Uncontended call succeeds with full remaining budget.
        assert!(waiter.run_with_budget(&spec, limit, 200).is_ok());
        assert_eq!(observed_mutex.load(Ordering::Acquire), 200);
        assert!(waiter.run_cancellable_with_budget(&spec, limit, 200, &cancel).is_ok());
        assert_eq!(observed_mutex.load(Ordering::Acquire), 200);
    });
    assert_eq!(checked, Some(()));
}

#[derive(Clone)]
struct CeilingBudgetSpyRunner {
    ceiling: Option<CliTimeoutSecs>,
    observed_budget_ms: Arc<std::sync::atomic::AtomicU64>,
}

impl ProcessRunner for CeilingBudgetSpyRunner {
    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        self.ceiling
    }

    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        Err(ProcessError::NoScriptedResponse)
    }

    fn run_with_budget(
        &mut self,
        _spec: &CommandSpec,
        _timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<ProcessOutput, ProcessError> {
        self.observed_budget_ms.store(budget_ms, std::sync::atomic::Ordering::Release);
        Ok(ProcessOutput::new(ProcessExit::SUCCESS, "ok".to_owned(), String::new()))
    }

    fn run_cancellable_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
        _cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        self.run_with_budget(spec, timeout, budget_ms).map(Some)
    }
}

#[test]
fn shortest_cli_limit_and_timeout_only_threaded_spawn_deduct_setup() {
    use std::sync::atomic::{AtomicU64, Ordering};

    let t1 = CliTimeoutSecs::const_new::<1>();
    let t2 = CliTimeoutSecs::const_new::<2>();
    let t5 = CliTimeoutSecs::const_new::<5>();
    assert_eq!(super::super::shortest_cli_limit(None, None, None), None);
    assert_eq!(super::super::shortest_cli_limit(Some(t5), None, None), Some((t5, 5_000)));
    assert_eq!(super::super::shortest_cli_limit(None, Some(t2), None), Some((t2, 2_000)));
    assert_eq!(super::super::shortest_cli_limit(Some(t5), Some(t2), None), Some((t2, 2_000)));
    assert_eq!(super::super::shortest_cli_limit(Some(t2), Some(t5), None), Some((t2, 2_000)));
    assert_eq!(super::super::shortest_cli_limit(Some(t2), None, Some(10_000)), Some((t2, 2_000)));
    assert_eq!(super::super::shortest_cli_limit(Some(t2), None, Some(500)), Some((t2, 500)));
    assert_eq!(
        super::super::shortest_cli_limit(None, None, Some(250)),
        Some((CliTimeoutSecs::DEFAULT, 250))
    );

    let checked = sample_spec("cli-timeout-anchor", &[], "").map(|spec| {
        let seen_timeout_only = Arc::new(AtomicU64::new(u64::MAX));
        let mut spawner = ThreadedProcessSpawner::new(BudgetSpyRunner {
            prepare_delay_ms: 40,
            observed_budget_ms: Arc::clone(&seen_timeout_only),
        });
        let h1 = spawner.spawn_with_timeout(&spec, t1);
        assert!(h1.is_ok());
        if let Ok(mut h) = h1 {
            assert!(poll_until_done(&mut h, Duration::from_secs(5)).is_ok());
        }
        let got1 = seen_timeout_only.load(Ordering::Acquire);
        assert!(got1 > 0 && got1 <= 975, "expected deducted timeout-only budget, got {got1}");

        let seen_clamped = Arc::new(AtomicU64::new(u64::MAX));
        let mut spawner2 = ThreadedProcessSpawner::new(BudgetSpyRunner {
            prepare_delay_ms: 40,
            observed_budget_ms: Arc::clone(&seen_clamped),
        });
        let h2 = spawner2.spawn_with_budget(&spec, t1, 10_000);
        assert!(h2.is_ok());
        if let Ok(mut h) = h2 {
            assert!(poll_until_done(&mut h, Duration::from_secs(5)).is_ok());
        }
        let got2 = seen_clamped.load(Ordering::Acquire);
        assert!(got2 > 0 && got2 <= 975, "expected clamped budget, got {got2}");

        let seen_stop_budget = Arc::new(AtomicU64::new(u64::MAX));
        let mut spawner3 = ThreadedProcessSpawner::new(BudgetSpyRunner {
            prepare_delay_ms: 40,
            observed_budget_ms: Arc::clone(&seen_stop_budget),
        });
        let h3 = spawner3.spawn_with_stop_handle(&spec, None, Some(250));
        assert!(h3.is_ok());
        if let Ok(mut h) = h3 {
            assert!(poll_until_done(&mut h, Duration::from_secs(5)).is_ok());
        }
        let got3 = seen_stop_budget.load(Ordering::Acquire);
        assert!(got3 > 0 && got3 <= 225, "expected stop-handle budget, got {got3}");
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn timeout_only_mutex_wait_deducts_and_expires_budget() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    let t1 = CliTimeoutSecs::const_new::<1>();
    let t2 = CliTimeoutSecs::const_new::<2>();
    let checked = sample_spec("cli-mutex-timeout-anchor", &[], "").map(|spec| {
        let seen_mutex = Arc::new(AtomicU64::new(u64::MAX));
        let clock = Arc::new(ManualClock::new());
        let mut shared = super::super::SharedProcessRunner::with_clock(
            CeilingBudgetSpyRunner {
                ceiling: Some(t1),
                observed_budget_ms: Arc::clone(&seen_mutex),
            },
            Arc::clone(&clock),
        );
        let hold_and_advance = |runner: super::super::SharedProcessRunner<
            CeilingBudgetSpyRunner,
            Arc<ManualClock>,
        >,
                                clk: Arc<ManualClock>,
                                advance_ms: u64| {
            let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel::<()>(1);
            let (anchored_tx, anchored_rx) = std::sync::mpsc::sync_channel::<()>(1);
            runner.set_after_pre_lock_signal(anchored_tx);
            let handle = thread::spawn(move || {
                drop(runner.inspect(|_| {
                    let _ = locked_tx.send(());
                    assert_eq!(anchored_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
                    let _ = clk.advance_millis(advance_ms);
                }));
            });
            assert_eq!(locked_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            handle
        };

        let holder = hold_and_advance(shared.clone(), Arc::clone(&clock), 45);
        assert!(shared.run(&spec).is_ok());
        drop(holder.join());
        assert_eq!(seen_mutex.load(Ordering::Acquire), 955);

        seen_mutex.store(u64::MAX, Ordering::Release);
        let holder2 = hold_and_advance(shared.clone(), Arc::clone(&clock), 45);
        let cancel = AtomicBool::new(false);
        assert!(shared.run_cancellable_with_timeout(&spec, t2, &cancel).is_ok());
        drop(holder2.join());
        assert_eq!(seen_mutex.load(Ordering::Acquire), 955);

        seen_mutex.store(u64::MAX, Ordering::Release);
        let holder3 = hold_and_advance(shared.clone(), Arc::clone(&clock), 1_000);
        assert_eq!(shared.run_with_timeout(&spec, t1), Err(ProcessError::TimedOut { timeout: t1 }));
        drop(holder3.join());
        assert_eq!(seen_mutex.load(Ordering::Acquire), u64::MAX);
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn std_process_runner_anchors_deadline_before_spawn() {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    #[derive(Clone)]
    struct SteppingClock {
        now_ms: Arc<AtomicU64>,
        reads: Arc<AtomicUsize>,
    }

    impl ClockPort for SteppingClock {
        fn now(&self) -> MonotonicInstant {
            let _ = self.reads.fetch_add(1, Ordering::AcqRel);
            let prev = self.now_ms.fetch_add(250, Ordering::AcqRel);
            MonotonicInstant::from_millis(prev)
        }

        fn sleep(&self, _duration: Duration) {}
    }

    let checked = sample_spec("/bin/sh", &["-c", "sleep 5"], "")
        .zip(sample_spec("/nonexistent/symbiote-anchor-before-spawn-probe", &[], ""))
        .map(|(spec, missing_spec)| {
            // 1. Failing spawn MUST still read the clock once before command.spawn() fails;
            //    moving the anchor after spawn leaves reads == 0 and fails this assertion.
            let fail_reads = Arc::new(AtomicUsize::new(0));
            let fail_clock = SteppingClock {
                now_ms: Arc::new(AtomicU64::new(100)),
                reads: Arc::clone(&fail_reads),
            };
            let mut fail_runner = StdProcessRunner::with_clock(fail_clock);
            assert!(matches!(
                fail_runner.spawn_with_budget(&missing_spec, CliTimeoutSecs::const_new::<2>(), 200),
                Err(ProcessError::SpawnFailed { .. })
            ));
            assert_eq!(fail_reads.load(Ordering::Acquire), 1);

            // 2. Successful spawn anchors at 100 (+200 = 300) so post-spawn try_wait (350) times out.
            let ok_reads = Arc::new(AtomicUsize::new(0));
            let clock = SteppingClock {
                now_ms: Arc::new(AtomicU64::new(100)),
                reads: Arc::clone(&ok_reads),
            };
            let mut runner = StdProcessRunner::with_clock(clock);
            let handle = runner.spawn_with_budget(&spec, CliTimeoutSecs::const_new::<2>(), 200);
            assert!(handle.is_ok());
            assert_eq!(ok_reads.load(Ordering::Acquire), 1);
            if let Ok(mut h) = handle {
                assert_eq!(
                    h.try_wait(),
                    Err(ProcessError::TimedOut { timeout: CliTimeoutSecs::const_new::<2>() })
                );
            }
        });
    assert_eq!(checked, Some(()));
}

/// Stops at once, and its status also gives the output.
struct StoppedWithOutput;

impl SpawnedProcess for StoppedWithOutput {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Ok(())
    }

    fn poll_stop_status(&mut self) -> ProcessStopStatus {
        ProcessStopStatus::ConfirmedWithOutput {
            output: ProcessOutput::new(ProcessExit::SUCCESS, "out", ""),
            termination: ConfirmedTermination::from_reaped_group(
                ContainmentTier::ProcessGroupOnly,
                SessionEscapeStatus::UnverifiedProcessGroupOnly,
            ),
        }
    }
}

#[derive(Clone)]
struct LeavesStoppedWithOutput;

impl ProcessRunner for LeavesStoppedWithOutput {
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        Err(ProcessError::NoScriptedResponse)
    }

    fn run_with_stop_handle(
        &mut self,
        _spec: &CommandSpec,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Option<ProcessOutput>, crate::ProcessFailure> {
        Err(crate::ProcessFailure::with_unconfirmed_stop(
            ProcessError::UnconfirmedTermination("may still run".to_owned()),
            crate::BoxedSpawnedProcess::new(Box::new(StoppedWithOutput)),
        ))
    }
}

#[test]
fn stop_that_comes_with_an_output_is_confirmed_by_the_threaded_handle() {
    let asks: [fn(&mut crate::ThreadedProcessHandle) -> bool; 3] = [
        |handle| handle.kill().is_ok() && handle.poll_stop_status().is_confirmed(),
        |handle| handle.poll_stop_status().is_confirmed(),
        |handle| handle.poll_stop_status_after_kill_exhaustion().is_confirmed(),
    ];
    for ask in asks {
        let checked = sample_spec("cli", &[], "").and_then(|spec| {
            let mut spawner = ThreadedProcessSpawner::new(LeavesStoppedWithOutput);
            let mut handle = spawner.spawn(&spec).ok()?;
            let ended = poll_until_done(&mut handle, Duration::from_secs(10));
            assert!(matches!(ended, Err(ProcessError::UnconfirmedTermination(_))));
            Some(ask(&mut handle))
        });
        assert_eq!(checked, Some(true));
    }
}

/// Return the handle of a run whose thread has ended.
fn handle_after_the_end<R: ProcessRunner + Clone + Send + 'static>(
    runner: R,
) -> Option<crate::ThreadedProcessHandle> {
    let spec = sample_spec("cli", &[], "")?;
    let (ended_tx, ended_rx) = std::sync::mpsc::sync_channel(1);
    let handle = ThreadedProcessSpawner::new(runner)
        .spawn_with_join_signal(&spec, None, None, None, ended_tx)
        .ok()?;
    ended_rx.recv_timeout(Duration::from_secs(10)).ok()?;
    Some(handle)
}

#[test]
fn output_of_a_confirmed_stop_is_given_once_after_a_kill() {
    let checked = handle_after_the_end(LeavesStoppedWithOutput).and_then(|mut handle| {
        assert_eq!(handle.kill(), Ok(()));
        let output = handle.poll_stop_status().into_output()?;
        assert_eq!(output.stdout, "out");
        assert!(matches!(handle.poll_stop_status(), ProcessStopStatus::ConfirmedStopped(_)));
        handle.try_wait().err()
    });
    assert_eq!(
        checked,
        Some(ProcessError::IoFailed("process handle already completed".to_owned()))
    );
}

#[test]
fn error_of_a_finished_run_stays_for_the_poll_after_a_kill() {
    let checked = handle_after_the_end(FakeProcessRunner::new()).and_then(|mut handle| {
        assert_eq!(handle.kill(), Ok(()));
        assert!(matches!(handle.poll_stop_status(), ProcessStopStatus::ConfirmedStopped(_)));
        handle.try_wait().err()
    });
    assert_eq!(checked, Some(ProcessError::NoScriptedResponse));
}

#[path = "threaded_process_spawner_run_resource.rs"]
mod run_resource;

#[test]
fn threaded_handle_preserves_unconfirmed_stop_from_runner() {
    use std::sync::atomic::{AtomicU8, Ordering};

    struct FlippingStopHandle(Arc<AtomicU8>);

    impl SpawnedProcess for FlippingStopHandle {
        fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
            Ok(None)
        }

        fn kill(&mut self) -> Result<(), ProcessError> {
            if self.0.load(Ordering::Acquire) >= 2 {
                Ok(())
            } else {
                Err(ProcessError::IoFailed("EPERM".to_owned()))
            }
        }

        fn poll_stop_status(&mut self) -> super::super::ProcessStopStatus {
            match self.0.load(Ordering::Acquire) {
                0 => super::super::ProcessStopStatus::StillRunning,
                1 => super::super::ProcessStopStatus::Inconclusive,
                _ => super::super::ProcessStopStatus::ConfirmedStopped(
                    super::super::ConfirmedTermination::from_reaped_group(
                        ContainmentTier::ProcessGroupOnly,
                        SessionEscapeStatus::UnverifiedProcessGroupOnly,
                    ),
                ),
            }
        }
    }

    #[derive(Clone)]
    struct UnconfirmedRunner {
        state: Arc<AtomicU8>,
    }

    impl ProcessRunner for UnconfirmedRunner {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            Err(ProcessError::UnconfirmedTermination("EPERM".to_owned()))
        }

        fn run_with_stop_handle(
            &mut self,
            _spec: &CommandSpec,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            _cancelled: Option<&std::sync::atomic::AtomicBool>,
        ) -> Result<Option<ProcessOutput>, super::super::ProcessFailure> {
            Err(super::super::ProcessFailure::with_unconfirmed_stop(
                ProcessError::UnconfirmedTermination("EPERM".to_owned()),
                super::super::BoxedSpawnedProcess::new(Box::new(FlippingStopHandle(Arc::clone(
                    &self.state,
                )))),
            ))
        }
    }

    let checked = sample_spec("cli-unconfirmed", &[], "").map(|spec| {
        let state = Arc::new(AtomicU8::new(0));
        let runner = UnconfirmedRunner { state: Arc::clone(&state) };
        let mut spawner = ThreadedProcessSpawner::new(runner);
        let handle = spawner.spawn(&spec);
        assert!(handle.is_ok());
        if let Ok(mut h) = handle {
            let deadline = Instant::now() + Duration::from_secs(5);
            let err = loop {
                match h.try_wait() {
                    Ok(None) => {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(1));
                    }
                    other => break other,
                }
            };
            assert!(matches!(err, Err(ProcessError::UnconfirmedTermination(_))));
            // Subsequent try_wait still reports UnconfirmedTermination, not completed.
            assert!(matches!(h.try_wait(), Err(ProcessError::UnconfirmedTermination(_))));
            assert!(h.kill().is_err());
            assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::StillRunning);
            state.store(1, Ordering::Release);
            assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::Inconclusive);
            state.store(2, Ordering::Release);
            assert_eq!(
                h.poll_stop_status(),
                super::super::ProcessStopStatus::ConfirmedStopped(
                    super::super::ConfirmedTermination::from_reaped_group(
                        ContainmentTier::ProcessGroupOnly,
                        SessionEscapeStatus::UnverifiedProcessGroupOnly,
                    )
                )
            );
            assert_eq!(h.kill(), Ok(()));
        }
    });
    assert_eq!(checked, Some(()));
}

struct TaggedStopHandle {
    stopped: Arc<std::sync::atomic::AtomicBool>,
    kill_count: Arc<std::sync::atomic::AtomicU8>,
}

impl SpawnedProcess for TaggedStopHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        let _ = self.kill_count.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
            Ok(())
        } else {
            Err(ProcessError::IoFailed("EPERM".to_owned()))
        }
    }

    fn poll_stop_status(&mut self) -> super::super::ProcessStopStatus {
        if self.stopped.load(std::sync::atomic::Ordering::Acquire) {
            super::super::ProcessStopStatus::ConfirmedStopped(
                super::super::ConfirmedTermination::from_reaped_group(
                    ContainmentTier::ProcessGroupOnly,
                    SessionEscapeStatus::UnverifiedProcessGroupOnly,
                ),
            )
        } else {
            super::super::ProcessStopStatus::StillRunning
        }
    }
}

struct PairUnconfirmedRunner {
    stopped_a: Arc<std::sync::atomic::AtomicBool>,
    stopped_b: Arc<std::sync::atomic::AtomicBool>,
    kills_a: Arc<std::sync::atomic::AtomicU8>,
    kills_b: Arc<std::sync::atomic::AtomicU8>,
    a_done_tx: Option<std::sync::mpsc::SyncSender<()>>,
    b_done_tx: Option<std::sync::mpsc::SyncSender<()>>,
}

impl ProcessRunner for PairUnconfirmedRunner {
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        Err(ProcessError::UnconfirmedTermination("pair".to_owned()))
    }

    fn run_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Option<ProcessOutput>, super::super::ProcessFailure> {
        let is_a = spec.program.as_str() == "job-a";
        let (stopped, kill_count, tx, msg) = if is_a {
            (&self.stopped_a, &self.kills_a, self.a_done_tx.take(), "job-a stuck")
        } else {
            (&self.stopped_b, &self.kills_b, self.b_done_tx.take(), "job-b stuck")
        };
        if let Some(done_tx) = tx {
            let _ = done_tx.send(());
        }
        Err(super::super::ProcessFailure::with_unconfirmed_stop(
            ProcessError::UnconfirmedTermination(msg.to_owned()),
            super::super::BoxedSpawnedProcess::new(Box::new(TaggedStopHandle {
                stopped: Arc::clone(stopped),
                kill_count: Arc::clone(kill_count),
            })),
        ))
    }
}

#[test]
fn shared_runner_never_swaps_unconfirmed_stop_handles_across_concurrent_jobs() {
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use std::sync::mpsc;

    let checked =
        sample_spec("job-a", &[], "").zip(sample_spec("job-b", &[], "")).map(|(spec_a, spec_b)| {
            let stopped_a = Arc::new(AtomicBool::new(false));
            let stopped_b = Arc::new(AtomicBool::new(false));
            let kills_a = Arc::new(AtomicU8::new(0));
            let kills_b = Arc::new(AtomicU8::new(0));
            let (a_done_tx, a_done_rx) = mpsc::sync_channel::<()>(1);
            let (b_done_tx, b_done_rx) = mpsc::sync_channel::<()>(1);
            let shared = super::super::SharedProcessRunner::new(PairUnconfirmedRunner {
                stopped_a: Arc::clone(&stopped_a),
                stopped_b: Arc::clone(&stopped_b),
                kills_a: Arc::clone(&kills_a),
                kills_b: Arc::clone(&kills_b),
                a_done_tx: Some(a_done_tx),
                b_done_tx: Some(b_done_tx),
            });
            let mut spawner = ThreadedProcessSpawner::new(shared);
            let handle_a = spawner.spawn(&spec_a);
            assert!(handle_a.is_ok());
            assert_eq!(a_done_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            let handle_b = spawner.spawn(&spec_b);
            assert!(handle_b.is_ok());
            assert_eq!(b_done_rx.recv_timeout(Duration::from_secs(5)), Ok(()));

            if let (Ok(mut a), Ok(mut b)) = (handle_a, handle_b) {
                let deadline = Instant::now() + Duration::from_secs(5);
                let err_b = loop {
                    match b.try_wait() {
                        Ok(None) => {
                            assert!(Instant::now() < deadline);
                            thread::sleep(Duration::from_millis(1));
                        }
                        other => break other,
                    }
                };
                let err_a = loop {
                    match a.try_wait() {
                        Ok(None) => {
                            assert!(Instant::now() < deadline);
                            thread::sleep(Duration::from_millis(1));
                        }
                        other => break other,
                    }
                };
                assert_eq!(
                    err_b,
                    Err(ProcessError::UnconfirmedTermination("job-b stuck".to_owned()))
                );
                assert_eq!(
                    err_a,
                    Err(ProcessError::UnconfirmedTermination("job-a stuck".to_owned()))
                );

                stopped_a.store(true, Ordering::Release);
                assert!(b.kill().is_err());
                assert_eq!(kills_b.load(Ordering::Acquire), 1);
                assert_eq!(kills_a.load(Ordering::Acquire), 0);
                assert_eq!(b.poll_stop_status(), super::super::ProcessStopStatus::StillRunning);
                assert_eq!(
                    a.poll_stop_status(),
                    super::super::ProcessStopStatus::ConfirmedStopped(
                        super::super::ConfirmedTermination::from_reaped_group(
                            ContainmentTier::ProcessGroupOnly,
                            SessionEscapeStatus::UnverifiedProcessGroupOnly,
                        )
                    )
                );

                stopped_b.store(true, Ordering::Release);
                assert_eq!(
                    b.poll_stop_status(),
                    super::super::ProcessStopStatus::ConfirmedStopped(
                        super::super::ConfirmedTermination::from_reaped_group(
                            ContainmentTier::ProcessGroupOnly,
                            SessionEscapeStatus::UnverifiedProcessGroupOnly,
                        )
                    )
                );
            }
        });
    assert_eq!(checked, Some(()));
}

#[test]
fn threaded_handle_retains_unconfirmed_termination_without_stop_handle() {
    use std::sync::mpsc;

    struct GatedNoHandleUnconfirmed {
        entered_tx: Option<mpsc::SyncSender<()>>,
        release_rx: Option<mpsc::Receiver<()>>,
    }

    impl ProcessRunner for GatedNoHandleUnconfirmed {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            if let Some(tx) = self.entered_tx.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_rx.take() {
                let _ = rx.recv();
            }
            Err(ProcessError::UnconfirmedTermination("cancelled race".to_owned()))
        }
    }

    // Case 1: FakeProcessRunner returns UnconfirmedTermination with no retained stop handle.
    let checked = sample_spec("cli-unconfirmed-no-handle", &[], "").map(|spec| {
        let mut fake = FakeProcessRunner::new();
        fake.push_error(ProcessError::UnconfirmedTermination("no handle".to_owned()));
        let mut spawner = ThreadedProcessSpawner::new(fake);
        let handle = spawner.spawn(&spec);
        assert!(handle.is_ok());
        if let Ok(mut h) = handle {
            let deadline = Instant::now() + Duration::from_secs(5);
            let err = loop {
                match h.try_wait() {
                    Ok(None) => {
                        assert!(Instant::now() < deadline);
                        thread::sleep(Duration::from_millis(1));
                    }
                    other => break other,
                }
            };
            assert_eq!(err, Err(ProcessError::UnconfirmedTermination("no handle".to_owned())));
            assert!(matches!(h.try_wait(), Err(ProcessError::UnconfirmedTermination(_))));
            assert!(matches!(h.kill(), Err(ProcessError::UnconfirmedTermination(_))));
            assert_eq!(h.poll_stop_status(), super::super::ProcessStopStatus::Inconclusive);
        }

        // Case 2: Cancellation arrives before outcome delivery; unconfirmed error is NOT suppressed.
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let shared = super::super::SharedProcessRunner::new(GatedNoHandleUnconfirmed {
            entered_tx: Some(entered_tx),
            release_rx: Some(release_rx),
        });
        let mut cancel_spawner = ThreadedProcessSpawner::new(shared);
        let handle2 = cancel_spawner.spawn(&spec);
        assert!(handle2.is_ok());
        if let Ok(mut h2) = handle2 {
            assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            assert!(h2.kill().is_err());
            let _ = release_tx.send(());
            let deadline = Instant::now() + Duration::from_secs(5);
            while h2.poll_stop_status() == super::super::ProcessStopStatus::StillRunning {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(h2.poll_stop_status(), super::super::ProcessStopStatus::Inconclusive);
            assert!(matches!(h2.kill(), Err(ProcessError::UnconfirmedTermination(_))));
        }
    });
    assert_eq!(checked, Some(()));
}

#[test]
fn run_cancellable_skips_execution_before_and_after_mutex_acquisition() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    let checked = sample_spec("cli-check", &[], "payload").map(|spec| {
        let mut plain = FakeProcessRunner::new();
        plain.push_stdout("never");
        let already_cancelled = AtomicBool::new(true);
        assert_eq!(plain.run_cancellable(&spec, &already_cancelled), Ok(None));
        assert_eq!(plain.recorded(), &[]);
        assert_eq!(plain.remaining(), 1);

        let shared = super::super::SharedProcessRunner::new(plain);
        {
            let mut same_thread_clone = shared.clone();
            // Pre-lock cancellation check returns without attempting to lock (no deadlock).
            assert_eq!(
                shared
                    .inspect(|_| { same_thread_clone.run_cancellable(&spec, &already_cancelled) }),
                Ok(Ok(None))
            );
        }

        // Deterministically hit the post-lock cancellation check while mutex is held.
        let cancelled = Arc::new(AtomicBool::new(false));
        let (after_pre_lock_tx, after_pre_lock_rx) = mpsc::sync_channel::<()>(1);
        shared.set_after_pre_lock_signal(after_pre_lock_tx);
        let mut worker_runner = shared.clone();
        let worker_cancelled = Arc::clone(&cancelled);
        let worker_spec = spec;

        let join_out = shared.inspect(|_| {
            let join = thread::spawn(move || {
                worker_runner.run_cancellable(&worker_spec, &worker_cancelled)
            });
            assert_eq!(after_pre_lock_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            cancelled.store(true, Ordering::Release);
            join
        });
        assert!(join_out.is_ok());
        if let Ok(join) = join_out {
            assert_eq!(join.join().ok(), Some(Ok(None)));
        }
        assert_eq!(
            shared.inspect(|locked| (locked.recorded().to_vec(), locked.remaining())),
            Ok((Vec::new(), 1))
        );
    });
    assert_eq!(checked, Some(()));
}

struct DelayedBoxedProc {
    polls: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl SpawnedProcess for DelayedBoxedProc {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Err(ProcessError::IoFailed("busy".to_owned()))
    }

    fn poll_stop_status(&mut self) -> super::super::ProcessStopStatus {
        if self.polls.fetch_add(1, std::sync::atomic::Ordering::AcqRel) == 0 {
            super::super::ProcessStopStatus::StillRunning
        } else {
            super::super::ProcessStopStatus::ConfirmedStopped(
                super::super::ConfirmedTermination::from_threaded_worker_exit(
                    crate::runner::RunStopped::for_test(),
                ),
            )
        }
    }
}

struct ControllableProcStop {
    kill_ok: std::sync::Arc<std::sync::atomic::AtomicBool>,
    status: std::sync::Arc<std::sync::Mutex<super::super::ProcessStopStatus>>,
}

impl SpawnedProcess for ControllableProcStop {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        if self.kill_ok.load(std::sync::atomic::Ordering::Acquire) {
            Ok(())
        } else {
            Err(ProcessError::IoFailed("busy".to_owned()))
        }
    }

    fn poll_stop_status(&mut self) -> super::super::ProcessStopStatus {
        self.status.lock().map_or(super::super::ProcessStopStatus::Inconclusive, |g| g.clone())
    }
}

#[derive(Clone)]
enum ProcMode {
    OkOut,
    OkNone,
    TerminalErr,
    Unconfirmed {
        kill_ok: std::sync::Arc<std::sync::atomic::AtomicBool>,
        status: std::sync::Arc<std::sync::Mutex<super::super::ProcessStopStatus>>,
    },
    WaitCancel {
        entered: std::sync::Arc<std::sync::Mutex<Option<std::sync::mpsc::SyncSender<()>>>>,
        release: std::sync::Arc<std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
    },
}

#[derive(Clone)]
struct MatrixThreadedRunner {
    modes: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<ProcMode>>>,
}

impl ProcessRunner for MatrixThreadedRunner {
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        Err(ProcessError::NoScriptedResponse)
    }

    fn run_with_stop_handle(
        &mut self,
        _spec: &CommandSpec,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Option<ProcessOutput>, super::super::ProcessFailure> {
        match self.modes.lock().ok().and_then(|mut q| q.pop_front()) {
            Some(ProcMode::OkOut) => Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "ok", ""))),
            Some(ProcMode::OkNone) => Ok(None),
            Some(ProcMode::TerminalErr) => Err(super::super::ProcessFailure::Terminal(
                ProcessError::IoFailed("term".to_owned()),
            )),
            Some(ProcMode::Unconfirmed { kill_ok, status }) => {
                Err(super::super::ProcessFailure::with_unconfirmed_stop(
                    ProcessError::UnconfirmedTermination("unconf".to_owned()),
                    super::super::BoxedSpawnedProcess::new(Box::new(ControllableProcStop {
                        kill_ok,
                        status,
                    })),
                ))
            }
            Some(ProcMode::WaitCancel { entered, release }) => {
                if let Some(tx) = entered.lock().ok().and_then(|mut s| s.take()) {
                    let _ = tx.send(());
                }
                if let Some(rx) = release.lock().ok().and_then(|mut s| s.take()) {
                    let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
                }
                Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "suppressed", "")))
            }
            None => Err(super::super::ProcessFailure::Terminal(ProcessError::NoScriptedResponse)),
        }
    }
}

struct NonAdoptingFailureHandle {
    kills: Arc<std::sync::atomic::AtomicUsize>,
    dropped: Arc<std::sync::atomic::AtomicBool>,
}
impl SpawnedProcess for NonAdoptingFailureHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }
    fn kill(&mut self) -> Result<(), ProcessError> {
        let _ = self.kills.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Err(ProcessError::IoFailed("simulated unkillable".to_owned()))
    }
    fn adopt_orphan_on_drop(&self) -> bool {
        false
    }
}
impl Drop for NonAdoptingFailureHandle {
    fn drop(&mut self) {
        self.dropped.store(true, std::sync::atomic::Ordering::Release);
    }
}

fn verify_contradictory_kill_retains_stop_handle(
    h: &mut super::super::ThreadedProcessHandle,
    stop_fallback: &Arc<Mutex<ProcessStopStatus>>,
) {
    assert!(matches!(h.kill(), Err(ProcessError::UnconfirmedTermination(_))));
    assert!(format!("{h:?}").contains("has_unconfirmed_stop: true"));
    assert_eq!(h.poll_stop_status(), ProcessStopStatus::StillRunning);
    if let Ok(mut guard) = stop_fallback.lock() {
        *guard = ProcessStopStatus::Inconclusive;
    }
    assert!(matches!(h.kill(), Err(ProcessError::UnconfirmedTermination(_))));
    assert!(format!("{h:?}").contains("has_unconfirmed_stop: true"));
    assert_eq!(h.poll_stop_status(), ProcessStopStatus::Inconclusive);
    let real_witness = ConfirmedTermination::from_reaped_group(
        ContainmentTier::ProcessGroupOnly,
        SessionEscapeStatus::UnverifiedProcessGroupOnly,
    );
    if let Ok(mut guard) = stop_fallback.lock() {
        *guard = ProcessStopStatus::ConfirmedStopped(real_witness);
    }
    assert_eq!(h.kill(), Ok(()));
    assert_eq!(h.poll_stop_status(), ProcessStopStatus::ConfirmedStopped(real_witness));
}

#[test]
fn covers_orphan_reaper_loop_and_adopt_failure_without_stop_handle() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering as AtomicOrdering};

    use super::super::{BoxedSpawnedProcess, ProcessFailure, adopt_failure_stop_handle};

    assert_eq!(
        adopt_failure_stop_handle(ProcessFailure::Unconfirmed {
            error: ProcessError::UnconfirmedTermination("none".to_owned()),
            stop_handle: None,
        }),
        ProcessError::UnconfirmedTermination("none".to_owned())
    );

    let polls = Arc::new(AtomicU8::new(0));
    let mut boxed =
        BoxedSpawnedProcess::new(Box::new(DelayedBoxedProc { polls: Arc::clone(&polls) }));
    let confirmed =
        (0..10).any(|_| crate::Orphan::try_confirm_stopped(&mut boxed, crate::FailedTries::Few));
    assert!(confirmed);
    assert!(polls.load(AtomicOrdering::Acquire) >= 2);

    // Non-adopting simulated handle must NEVER spawn a real SystemClock orphan-reaper thread.
    let sim_kills = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sim_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sim_boxed = BoxedSpawnedProcess::new(Box::new(NonAdoptingFailureHandle {
        kills: Arc::clone(&sim_kills),
        dropped: Arc::clone(&sim_dropped),
    }));
    assert!(!sim_boxed.adopt_orphan_on_drop());
    let sim_err = adopt_failure_stop_handle(ProcessFailure::with_unconfirmed_stop(
        ProcessError::UnconfirmedTermination("sim unconfirmed".to_owned()),
        sim_boxed,
    ));
    assert_eq!(sim_err, ProcessError::UnconfirmedTermination("sim unconfirmed".to_owned()));
    assert!(sim_dropped.load(AtomicOrdering::Acquire));
    assert_eq!(sim_kills.load(AtomicOrdering::Acquire), 0);
}

#[test]
fn threaded_spawner_maps_reaper_and_worker_thread_spawn_failures_to_spawn_failed() {
    use std::io;
    use std::sync::mpsc;

    let spec = sample_spec("codex", &["exec"], "");
    assert!(spec.is_some());
    if let Some(spec) = spec {
        let mut fake = FakeProcessRunner::new();
        fake.push_stdout("ok");
        fake.push_stdout("ok");
        fake.push_stdout("ok");
        fake.push_stdout("ok");
        let mut prepared = crate::runner::ProcessRunner::prepare_threaded_with(
            &mut fake,
            &spec,
            FakeProcessRunner::new(),
        );
        assert!(crate::runner::ProcessRunner::run(&mut prepared, &spec).is_ok());
        let mut spawner = ThreadedProcessSpawner::with_clock(fake, Arc::new(ManualClock::new()));

        let reaper_err =
            spawner.spawn_inner_with_thread_spawner(&spec, None, None, None, None, &mut |_task| {
                Err(io::Error::new(io::ErrorKind::WouldBlock, "reaper-eagain"))
            });
        assert_eq!(
            reaper_err.err(),
            Some(ProcessError::SpawnFailed {
                program: "codex".to_owned(),
                detail: "reaper-eagain".to_owned(),
            })
        );

        let (join_tx, join_rx) = mpsc::sync_channel::<()>(1);
        let mut attempt = 0usize;
        let worker_err = spawner.spawn_inner_with_thread_spawner(
            &spec,
            None,
            None,
            None,
            Some(join_tx),
            &mut |task| {
                attempt += 1;
                if attempt == 1 {
                    thread::Builder::new().spawn(task)
                } else {
                    Err(io::Error::new(io::ErrorKind::WouldBlock, "worker-eagain"))
                }
            },
        );
        assert_eq!(
            worker_err.err(),
            Some(ProcessError::SpawnFailed {
                program: "codex".to_owned(),
                detail: "worker-eagain".to_owned(),
            })
        );
        // Dropping handle_tx lets the reaper thread exit cleanly and notify join_rx.
        assert_eq!(join_rx.recv_timeout(Duration::from_secs(2)), Ok(()));

        // Succeeding spawn on the same ThreadedProcessSpawner<FakeProcessRunner, Arc<ManualClock>> covers Ok return.
        let ok_handle =
            spawner.spawn_inner_with_thread_spawner(&spec, None, None, None, None, &mut |task| {
                thread::Builder::new().spawn(task)
            });
        assert!(ok_handle.is_ok());
        if let Ok(mut handle) = ok_handle {
            let started = Instant::now();
            loop {
                match handle.try_wait() {
                    Ok(Some(out)) => {
                        assert_eq!(out.stdout, "ok");
                        break;
                    }
                    Ok(None) => {
                        assert!(started.elapsed() < Duration::from_secs(5));
                        thread::yield_now();
                    }
                    Err(err) => {
                        assert_eq!(format!("{err:?}"), "");
                        break;
                    }
                }
            }
        }
    }
}

#[test]
fn covers_threaded_process_handle_matrix() {
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::super::{
        ConfirmedTermination, ProcessStopStatus, ThreadedProcessHandle, ThreadedProcessSpawner,
    };

    let wait_done = |h: &mut ThreadedProcessHandle| -> Result<Option<ProcessOutput>, ProcessError> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match h.try_wait() {
                Ok(None) => {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(1));
                }
                other => return other,
            }
        }
    };

    let checked = sample_spec("threaded-matrix", &[], "").map(|spec| {
        let kill_confirmed = Arc::new(AtomicBool::new(true));
        let stop_confirmed = Arc::new(Mutex::new(ProcessStopStatus::ConfirmedStopped(
            ConfirmedTermination::from_threaded_worker_exit(crate::runner::RunStopped::for_test()),
        )));
        let kill_fallback = Arc::new(AtomicBool::new(true));
        let stop_fallback = Arc::new(Mutex::new(ProcessStopStatus::StillRunning));
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);

        let modes = Arc::new(Mutex::new(VecDeque::from([
            ProcMode::OkOut,
            ProcMode::OkOut,
            ProcMode::TerminalErr,
            ProcMode::OkNone,
            ProcMode::Unconfirmed { kill_ok: kill_confirmed, status: stop_confirmed },
            ProcMode::Unconfirmed { kill_ok: kill_fallback, status: Arc::clone(&stop_fallback) },
            ProcMode::WaitCancel {
                entered: Arc::new(Mutex::new(Some(entered_tx))),
                release: Arc::new(Mutex::new(Some(release_rx))),
            },
        ])));
        let mut spawner = ThreadedProcessSpawner::new(MatrixThreadedRunner { modes });

        if let Ok(mut h) = spawner.spawn(&spec) {
            assert!(format!("{h:?}").contains("ThreadedProcessHandle"));
            assert!(matches!(wait_done(&mut h), Ok(Some(_))));
            assert!(format!("{h:?}").contains("completed: true"));
            assert!(h.retain_resource(Box::new(123u32)).is_some());
        }
        if let Ok(mut h) = spawner.spawn_with_timeout(&spec, CliTimeoutSecs::const_new::<2>()) {
            assert!(matches!(wait_done(&mut h), Ok(Some(_))));
        }
        if let Ok(mut h) = spawner.spawn(&spec) {
            assert!(matches!(wait_done(&mut h), Err(ProcessError::IoFailed(_))));
        }
        if let Ok(mut h) = spawner.spawn(&spec) {
            assert!(matches!(wait_done(&mut h), Err(ProcessError::IoFailed(_))));
        }
        if let Ok(mut h) = spawner.spawn(&spec) {
            assert!(matches!(wait_done(&mut h), Err(ProcessError::UnconfirmedTermination(_))));
            assert!(format!("{h:?}").contains("has_unconfirmed_stop: true"));
            assert!(h.adopt_orphan_on_drop());
            assert_eq!(h.kill(), Ok(()));
            assert!(!h.adopt_orphan_on_drop());
        }
        if let Ok(mut h) = spawner.spawn(&spec) {
            assert!(matches!(wait_done(&mut h), Err(ProcessError::UnconfirmedTermination(_))));
            verify_contradictory_kill_retains_stop_handle(&mut h, &stop_fallback);
        }
        if let Ok(mut h) = spawner.spawn(&spec) {
            assert_eq!(entered_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            assert!(h.kill().is_err());
            let _ = release_tx.send(());
            let deadline = Instant::now() + Duration::from_secs(5);
            while !h.poll_stop_status().is_confirmed() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
        }
        if let Ok(mut h) = spawner.spawn_with_budget(&spec, CliTimeoutSecs::const_new::<1>(), 0) {
            assert!(matches!(wait_done(&mut h), Err(ProcessError::TimedOut { .. })));
        }
    });
    assert_eq!(checked, Some(()));
}
