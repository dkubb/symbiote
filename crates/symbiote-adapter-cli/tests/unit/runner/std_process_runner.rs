use super::*;

#[path = "std_process_runner_containment.rs"]
mod containment_tier;

mod new {
    use super::*;

    #[test]
    fn constructs_default_runner() {
        let runner = StdProcessRunner::new();
        assert_eq!(runner, StdProcessRunner::new());
        assert_eq!(runner.timeout(), CliTimeoutSecs::DEFAULT);
        assert_eq!(runner.env_policy(), &ChildEnvPolicy::minimal());
    }
}

mod with_clock {
    use super::*;

    #[test]
    fn wires_custom_clock_with_default_timeout() {
        let runner = StdProcessRunner::with_clock(ManualClock::new());
        assert_eq!(runner.timeout(), CliTimeoutSecs::DEFAULT);
        assert_eq!(runner.clock().now(), MonotonicInstant::ZERO);
    }
}

mod with_clock_and_timeout {
    use super::*;

    #[test]
    fn wires_custom_clock_and_explicit_timeout() {
        let runner = StdProcessRunner::with_clock_and_timeout(
            ManualClock::new(),
            CliTimeoutSecs::const_new::<5>(),
        );
        assert_eq!(runner.timeout(), CliTimeoutSecs::const_new::<5>());
        assert_eq!(runner.clock().now(), MonotonicInstant::ZERO);
        assert_eq!(runner.env_policy(), &ChildEnvPolicy::minimal());
    }
}

mod with_timeout {
    use super::*;

    #[test]
    fn overrides_default_timeout() {
        let custom = StdProcessRunner::new().with_timeout(CliTimeoutSecs::const_new::<15>());
        assert_eq!(custom.timeout(), CliTimeoutSecs::const_new::<15>());
    }
}

mod timeout {
    use super::*;

    #[test]
    fn returns_configured_timeout() {
        let runner = StdProcessRunner::new().with_timeout(CliTimeoutSecs::const_new::<11>());
        assert_eq!(runner.timeout(), CliTimeoutSecs::const_new::<11>());
    }
}

mod clock {
    use super::*;

    #[test]
    fn borrows_configured_clock() {
        let clock = ManualClock::new();
        let _ = clock.advance_millis(99);
        let runner = StdProcessRunner::with_clock(clock);
        assert_eq!(runner.clock().now(), MonotonicInstant::from_millis(99));
    }
}

mod with_clock_and_control {
    use super::*;

    #[test]
    fn wires_custom_clock_and_control_with_default_timeout() {
        let runner =
            StdProcessRunner::with_clock_and_control(ManualClock::new(), OsProcessControl::new());
        assert_eq!(runner.timeout(), CliTimeoutSecs::DEFAULT);
        assert_eq!(runner.clock().now(), MonotonicInstant::ZERO);
        assert_eq!(runner.control(), &OsProcessControl::new());
    }
}

mod with_clock_control_and_timeout {
    use super::*;

    #[test]
    fn wires_custom_clock_control_and_explicit_timeout() {
        let timeout = CliTimeoutSecs::const_new::<7>();
        let runner = StdProcessRunner::with_clock_control_and_timeout(
            ManualClock::new(),
            OsProcessControl::new(),
            timeout,
        );
        assert_eq!(runner.timeout(), timeout);
        assert_eq!(runner.control(), &OsProcessControl::new());
    }
}

mod control {
    use super::*;

    #[test]
    fn borrows_configured_process_control_port() {
        let runner = StdProcessRunner::new();
        assert_eq!(runner.control(), &OsProcessControl::new());
    }
}

mod control_mut {
    use super::*;

    #[test]
    fn mutably_borrows_configured_process_control_port() {
        let mut runner = StdProcessRunner::new();
        let control: &mut OsProcessControl = runner.control_mut();
        assert_eq!(*control, OsProcessControl::new());
    }
}

mod with_env_policy {
    use super::*;

    #[test]
    fn updates_default_runner_env_policy() {
        let policy = ChildEnvPolicy::network_proxy_and_ca();
        let runner = StdProcessRunner::new().with_env_policy(policy.clone());
        assert_eq!(runner.env_policy(), &policy);
    }
}

mod env_policy {
    use super::*;

    #[test]
    fn defaults_to_minimal_zero_secret_policy() {
        let runner = StdProcessRunner::new();
        assert_eq!(runner.env_policy(), &ChildEnvPolicy::minimal());
        assert!(!runner.env_policy().allows_any_secret());
    }
}

#[path = "std_process_runner_run.rs"]
mod process_runner;

#[path = "std_process_runner_spawner.rs"]
mod process_spawner;
