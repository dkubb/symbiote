use super::super::{
    BoxedSpawnedProcess, ChildEnvPolicy, ChildOutputStream, CliTimeoutSecs, CommandArgs,
    CommandSpec, CommandStdin, DEFAULT_LIVENESS_TIMEOUT_SECS, LivenessPolicy, LivenessState,
    LivenessTimeoutSecs, MAX_LIVENESS_TIMEOUT_SECS, ProcessError, ProcessOutput, ProgramName,
    SpawnedProcess, StreamSlots, build_std_command_with_env,
};

#[test]
fn evaluates_active_stalled_and_hard_timed_out_precedence_and_bounds() {
    use core::str::FromStr as _;
    use verin::ClosedSet as _;

    let default_live = LivenessTimeoutSecs::default();
    assert_eq!(default_live.as_u16(), DEFAULT_LIVENESS_TIMEOUT_SECS);
    assert_eq!(default_live.as_duration(), core::time::Duration::from_secs(120));
    assert_eq!(LivenessTimeoutSecs::MAX.as_u16(), MAX_LIVENESS_TIMEOUT_SECS);
    assert_eq!(LivenessTimeoutSecs::from_str("120"), Ok(default_live));
    assert!(LivenessTimeoutSecs::from_str("0").is_err());
    let encoded_live = serde_json::to_string(&default_live).ok();
    assert_eq!(
        encoded_live.as_deref().and_then(|s| serde_json::from_str::<LivenessTimeoutSecs>(s).ok()),
        Some(default_live)
    );
    assert!(serde_json::from_str::<LivenessTimeoutSecs>("0").is_err());
    assert!(serde_json::from_str::<LivenessTimeoutSecs>("\"120\"").is_err());

    for (idx, &state) in LivenessState::members().iter().enumerate() {
        assert_eq!(state.index(), idx);
        assert_eq!(*state.refined_index().as_inner(), idx);
        assert_eq!(LivenessState::verus_from_index(idx), Some(state));
        assert_eq!(LivenessState::verus_parse_bytes(state.as_str().as_bytes()), Some(state));
        assert_eq!(LivenessState::from_str(state.as_str()), Ok(state));
        assert_eq!(state.to_string(), state.as_str());
        let encoded = serde_json::to_string(&state).ok();
        assert_eq!(
            encoded.as_deref().and_then(|s| serde_json::from_str::<LivenessState>(s).ok()),
            Some(state)
        );
    }
    assert_eq!(LivenessState::verus_from_index(3), None);
    assert!(LivenessState::parse("unknown").is_err());
    assert!(serde_json::from_str::<LivenessState>("\"unknown\"").is_err());
    assert!(serde_json::from_str::<LivenessState>("123").is_err());

    let hard = CliTimeoutSecs::const_new::<10>();
    let live = LivenessTimeoutSecs::const_new::<3>();
    let policy = LivenessPolicy::new(hard, Some(live));
    assert_eq!(policy.hard_timeout(), hard);
    assert_eq!(policy.liveness_timeout(), Some(live));
    assert_eq!(policy.effective_liveness_ms(), Some(3_000));
    assert_eq!(policy.evaluate_elapsed_ms(2_999, 2_999), LivenessState::Active);
    assert_eq!(policy.evaluate_elapsed_ms(5_000, 3_000), LivenessState::Stalled);
    assert_eq!(policy.evaluate_elapsed_ms(10_000, 0), LivenessState::HardTimedOut);
    assert_eq!(policy.evaluate_elapsed_ms(10_000, 5_000), LivenessState::HardTimedOut);

    let clamped = LivenessPolicy::new(
        CliTimeoutSecs::const_new::<2>(),
        Some(LivenessTimeoutSecs::const_new::<5>()),
    );
    assert_eq!(clamped.effective_liveness_ms(), Some(2_000));

    let no_liveness = LivenessPolicy::new(hard, None);
    assert_eq!(no_liveness.effective_liveness_ms(), None);
    assert_eq!(no_liveness.evaluate_elapsed_ms(9_999, 9_999), LivenessState::Active);
    assert_eq!(no_liveness.evaluate_elapsed_ms(10_000, 0), LivenessState::HardTimedOut);
}

struct ZeroHandle;

impl SpawnedProcess for ZeroHandle {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        Ok(None)
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        Ok(())
    }
}

#[test]
fn build_std_command_injects_build_cache_env_and_tracks_observed_bytes() {
    use std::ffi::OsString;

    let spec = CommandSpec {
        program: ProgramName::AGY,
        args: CommandArgs::empty(),
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    let policy = ChildEnvPolicy::minimal()
        .with_build_cache(crate::env_policy::SharedBuildCacheMode::Sccache);
    let cmd = build_std_command_with_env(
        &spec,
        &policy,
        vec![(OsString::from("OPENAI_API_KEY"), OsString::from("secret"))],
    );
    let envs: Vec<(String, Option<String>)> = cmd
        .get_envs()
        .map(|(k, v)| {
            (k.to_string_lossy().into_owned(), v.map(|x| x.to_string_lossy().into_owned()))
        })
        .collect();
    assert!(envs.iter().any(|(k, v)| k == "RUSTC_WRAPPER" && v.as_deref() == Some("sccache")));
    assert!(!envs.iter().any(|(k, _)| k == "OPENAI_API_KEY"));

    let boxed = BoxedSpawnedProcess::new(Box::new(ZeroHandle));
    assert_eq!(boxed.observed_output_bytes(), 0);

    let (tx, stream) = ChildOutputStream::paired();
    assert!(tx.send_bytes(b"hello".to_vec()));
    let mut slots = StreamSlots {
        stdin: None,
        stdout: Some(stream.into_slot()),
        stderr: Some(ChildOutputStream::ready(b"err".to_vec()).into_slot()),
    };
    assert!(slots.poll_all().is_ok());
    assert_eq!(slots.observed_output_bytes(), 8);
}
