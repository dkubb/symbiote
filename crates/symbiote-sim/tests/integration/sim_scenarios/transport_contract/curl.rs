//! Exercise the public process boundary without resolving or running curl.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use symbiote_adapter_cli::{
    BoxedSpawnedProcess, ChildEnvPolicy, CliTimeoutSecs as Seconds, CommandSpec,
    ConfirmedTermination, ExitCode, FakeProcessRunner, ProcessError as Fault, ProcessExit,
    ProcessFailure, ProcessOutput, ProcessRunner, ProcessSpawner, ProcessStopStatus as Stop,
    ProgramName, SpawnedProcess, ThreadedProcessSpawner,
};
use symbiote_adapter_llm::{
    CurlHttpTransport, HttpStopStatus as Status, HttpTransport, HttpTransportSpawner,
    SpawnedHttpRequest, TimeoutSecs, TransportFailure as Failure,
};

use super::{
    Check, Clock, Error, Exchange, HttpHeader, HttpHeaders, HttpResponse, Name, check, fixture,
    redacted,
};

#[derive(Clone)]
struct Call {
    spec: CommandSpec,
    policy: ChildEnvPolicy,
    timeout: Option<Seconds>,
    budget: Option<u64>,
    cancelled: Option<bool>,
}

#[derive(Clone)]
struct Child {
    poll: Result<Option<ProcessOutput>, Fault>,
    kill: Result<(), Fault>,
    stop: Stop,
    exhausted: Stop,
}

impl SpawnedProcess for Child {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, Fault> {
        self.poll.clone()
    }
    fn kill(&mut self) -> Result<(), Fault> {
        self.kill.clone()
    }
    fn poll_stop_status(&mut self) -> Stop {
        self.stop.clone()
    }
    fn poll_stop_status_after_kill_exhaustion(&mut self) -> Stop {
        self.exhausted.clone()
    }
}

#[derive(Clone, Copy)]
enum Ownership {
    Terminal,
    Missing,
    Retained,
}

#[derive(Clone)]
struct Script {
    cap: Option<Seconds>,
    child: Child,
    failure: Option<(Fault, Ownership)>,
    call: Option<Call>,
    prepared: Option<CommandSpec>,
}

impl Script {
    fn new(x: &Exchange) -> Self {
        Self {
            cap: Some(Seconds::const_new::<3>()),
            child: Child {
                poll: Ok(Some(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    format!("{}\n200", x.response.body.as_str()),
                    "ignored",
                ))),
                kill: Ok(()),
                stop: Stop::StillRunning,
                exhausted: Stop::Inconclusive,
            },
            failure: None,
            call: None,
            prepared: None,
        }
    }

    fn dispatch(
        &mut self,
        spec: &CommandSpec,
        policy: &ChildEnvPolicy,
        timeout: Option<Seconds>,
        budget: Option<u64>,
        cancelled: Option<bool>,
    ) -> Result<Child, ProcessFailure> {
        if self.call.is_some() {
            return Err(ProcessFailure::Terminal(Fault::NoScriptedResponse));
        }
        self.call =
            Some(Call { spec: spec.clone(), policy: policy.clone(), timeout, budget, cancelled });
        match self.failure.clone() {
            None => Ok(self.child.clone()),
            Some((error, Ownership::Terminal)) => Err(ProcessFailure::Terminal(error)),
            Some((error, Ownership::Missing)) => {
                Err(ProcessFailure::Unconfirmed { error, stop_handle: None })
            }
            Some((error, Ownership::Retained)) => Err(ProcessFailure::with_unconfirmed_stop(
                error,
                BoxedSpawnedProcess::new(Box::new(self.child.clone())),
            )),
        }
    }
}

impl ProcessRunner for Script {
    fn max_timeout(&self) -> Option<Seconds> {
        self.cap
    }
    fn run(&mut self, _: &CommandSpec) -> Result<ProcessOutput, Fault> {
        Err(Fault::NoScriptedResponse)
    }
    fn prepare_threaded_with(&mut self, spec: &CommandSpec, fallback: Self) -> Self {
        self.prepared = Some(spec.clone());
        fallback
    }
    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        policy: &ChildEnvPolicy,
        timeout: Option<Seconds>,
        budget: Option<u64>,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.dispatch(spec, policy, timeout, budget, cancelled.map(|f| f.load(Ordering::Acquire)))?
            .poll
            .map_err(ProcessFailure::from_error)
    }
}

impl ProcessSpawner for Script {
    type Handle = Child;
    fn max_timeout(&self) -> Option<Seconds> {
        self.cap
    }
    fn spawn(&mut self, _: &CommandSpec) -> Result<Child, Fault> {
        Err(Fault::NoScriptedResponse)
    }
    fn spawn_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        policy: &ChildEnvPolicy,
        timeout: Option<Seconds>,
        budget: Option<u64>,
    ) -> Result<Child, ProcessFailure> {
        self.dispatch(spec, policy, timeout, budget, None)
    }
}

fn wire(spec: &CommandSpec, config: &str, seconds: &str) -> Check {
    check(
        spec.program == ProgramName::CURL
            && spec.working_dir.is_none()
            && spec.args.as_slice()
                == [
                    "-q",
                    "-sS",
                    "--globoff",
                    "-X",
                    "POST",
                    "--max-time",
                    seconds,
                    "--write-out",
                    "\n%{http_code}",
                    "-K",
                    "-",
                ],
        "curl argv",
    )?;
    check(spec.stdin.as_str() == config, "curl stdin")
}

fn verify(call: &Call, config: &str, ms: u64, cancellable: bool) -> Check {
    let decimal = format!("{}.{:03}", ms / 1000, ms % 1000);
    wire(&call.spec, config, decimal.trim_end_matches(".000"))?;
    check(
        call.policy == ChildEnvPolicy::network_proxy_and_ca()
            && call.cancelled.is_some() == cancellable,
        "curl environment and cancellation",
    )?;
    check(
        call.budget == Some(ms)
            && call.timeout.map(|s| u64::from(s.as_u16())) == Some(ms.div_ceil(1000)),
        "curl process limits",
    )
}

fn deadline() -> Error {
    Error::TimedOut("request deadline budget exhausted".into())
}

fn dispatches(x: &Exchange) -> Check {
    let req = &x.request;
    let flag = AtomicBool::new(false);
    let mut base = CurlHttpTransport::new(Script::new(x));
    check(
        base.program() == &ProgramName::CURL
            && base.env_policy() == ChildEnvPolicy::network_proxy_and_ca(),
        "curl defaults",
    )?;
    let worker = base.prepare_threaded(req);
    wire(base.runner().prepared.as_ref().ok_or("prepare missing")?, &x.config, "7")?;
    check(worker.runner().prepared.is_none(), "curl fallback")?;
    for (cap, expected) in
        [(None, None), (Some(Seconds::MAX), Some(600)), (Some(Seconds::const_new::<3>()), Some(3))]
    {
        base.runner_mut().cap = cap;
        check(
            HttpTransport::max_timeout_secs(&base).map(TimeoutSecs::as_u16) == expected
                && HttpTransportSpawner::max_timeout_secs(&base).map(TimeoutSecs::as_u16)
                    == expected,
            "curl ceiling",
        )?;
    }
    for (step, limit, cancellable, spawn) in [
        (0, None, false, false),
        (x.elapsed, None, true, false),
        (x.elapsed, Some(x.budget), false, false),
        (x.elapsed, Some(x.budget), true, false),
        (0, Some(1), false, true),
        (0, Some(1001), true, false),
        (x.elapsed, None, false, true),
        (x.elapsed, Some(x.budget), false, true),
        (0, Some(u64::MAX), false, true),
    ] {
        let mut curl = CurlHttpTransport::with_clock(Script::new(x), Clock::new(step));
        check(curl.clock().step == step, "curl clock")?;
        let result = match (spawn, cancellable, limit) {
            (true, _, Some(ms)) => {
                curl.spawn_post_json_with_budget(req, ms).and_then(|mut h| h.try_poll())
            }
            (true, _, None) => curl.spawn_post_json(req).and_then(|mut h| h.try_poll()),
            (false, true, Some(ms)) => curl.post_json_cancellable_with_budget(req, ms, &flag),
            (false, true, None) => curl.post_json_cancellable(req, &flag),
            (false, false, Some(ms)) => curl.post_json_with_budget(req, ms).map(Some),
            (false, false, None) => curl.post_json(req).map(Some),
        };
        check(result == Ok(Some(x.response.clone())), "curl response")?;
        verify(
            curl.runner().call.as_ref().ok_or("missing process call")?,
            &x.config,
            limit.unwrap_or(7000).min(3000) - step,
            cancellable,
        )?;
    }
    let mut curl = CurlHttpTransport::with_clock(Script::new(x), Clock::new(x.elapsed));
    for ms in [0, x.elapsed, x.elapsed - 1] {
        check(
            curl.post_json_with_budget(req, ms) == Err(deadline())
                && curl.spawn_post_json_with_budget(req, ms).err() == Some(deadline()),
            "curl exhausted",
        )?;
    }
    check(
        curl.post_json_cancellable(req, &AtomicBool::new(true)) == Ok(None)
            && curl.runner().call.is_none(),
        "curl short circuit",
    )?;
    let late = Arc::new(AtomicBool::new(false));
    let clock = Clock { cancel: Some(late.clone()), ..Clock::new(1) };
    let mut setup = CurlHttpTransport::with_clock(Script::new(x), clock);
    check(
        setup.post_json_cancellable(req, &late).is_ok()
            && setup.runner().call.as_ref().is_some_and(|call| call.cancelled == Some(true)),
        "runner sees the caller's flag",
    )?;
    curl.runner_mut().child.poll = Ok(None);
    check(curl.post_json_cancellable(req, &flag) == Ok(None), "runner cancellation")?;
    curl.runner_mut().call = None;
    check(
        curl.post_json(req)
            == Err(Error::IoFailed("curl process completed without captured output".into())),
        "missing output",
    )?;
    curl.runner_mut().call = None;
    curl.runner_mut().child.poll = Script::new(x).child.poll;
    curl.runner_mut().cap = None;
    check(curl.post_json(req) == Ok(x.response.clone()), "uncapped request")?;
    verify(curl.runner().call.as_ref().ok_or("uncapped call")?, &x.config, 7000 - x.elapsed, false)
}

fn security(x: &Exchange) -> Check {
    let mut req = x.request.clone();
    req.url = "http://example.org/v1".parse().map_err(fixture)?;
    let mut curl = CurlHttpTransport::with_clock(Script::new(x), Clock::default());
    for name in [
        "AUTHORIzaTION",
        "Proxy-Authorization",
        "X-API-Key",
        "X-Goog-Api-Key",
        "Api-Key",
        "X-Auth-Token",
        "Cookie",
        "Set-Cookie",
        "X-Other",
    ] {
        let header = if name == "X-Other" {
            HttpHeader {
                name: Name::try_new(name).map_err(fixture)?,
                value: x.request.headers.last().ok_or("credential")?.value.clone(),
            }
        } else {
            HttpHeader::plain(name.parse().map_err(fixture)?, x.secret.parse().map_err(fixture)?)
        };
        redacted(&format!("{header:?}"), &x.secret)?;
        req.headers =
            HttpHeaders::try_new(vec![HttpHeader::content_type_json(), header]).map_err(fixture)?;
        redacted(&format!("{req:?}"), &x.secret)?;
        let fallback = curl.prepare_threaded(&req);
        check(
            curl.post_json(&req) == Err(Error::InsecureAuthorizationEndpoint)
                && fallback.runner().call.is_none()
                && curl.runner().prepared.is_none()
                && curl.spawn_post_json(&req).err() == Some(Error::InsecureAuthorizationEndpoint)
                && curl.runner().call.is_none(),
            "remote plaintext credentials",
        )?;
    }
    req.headers = HttpHeaders::empty();
    check(curl.post_json(&req) == Ok(x.response.clone()), "public plaintext")?;
    req.url = "http://127.0.0.1/v1".parse().map_err(fixture)?;
    req.headers = x.request.headers.clone();
    curl.runner_mut().call = None;
    check(curl.post_json(&req) == Ok(x.response.clone()), "loopback credentials")
}

fn response_matches(response: &HttpResponse, code: u16, body: &str) -> Check {
    let status = response.status_code;
    check(
        status.as_u16() == code
            && status.is_success() == (200..300).contains(&code)
            && status.is_timeout() == (code == 408)
            && response.body.as_str() == body,
        "HTTP status and body",
    )
}

fn outputs(x: &Exchange, seed: u64) -> Check {
    let generated = 100 + u16::try_from(seed % 500).map_err(fixture)?;
    for code in [100, 199, 200, 299, 300, 408, 599, generated] {
        let mut curl = CurlHttpTransport::with_clock(Script::new(x), Clock::default());
        let body = if code == 100 { "" } else { x.response.body.as_str() };
        curl.runner_mut().child.poll = Ok(Some(ProcessOutput::new(
            ProcessExit::SUCCESS,
            format!("{body}\n {code}\r"),
            "ignored",
        )));
        let response = curl.post_json(&x.request).map_err(|_| "valid response")?;
        response_matches(&response, code, body)?;
    }
    for (exit, raw, error) in [
        (
            ProcessExit::SUCCESS,
            "200",
            Error::InvalidResponse("curl output missing trailing HTTP status line".into()),
        ),
        (
            ProcessExit::SUCCESS,
            "body\nxyz",
            Error::InvalidResponse("unparseable HTTP status code".into()),
        ),
        (
            ProcessExit::SUCCESS,
            "body\n0",
            Error::InvalidResponse("HTTP status code 0 outside 100..=599".into()),
        ),
        (
            ProcessExit::SUCCESS,
            "body\n99",
            Error::InvalidResponse("HTTP status code 99 outside 100..=599".into()),
        ),
        (
            ProcessExit::SUCCESS,
            "body\n600",
            Error::InvalidResponse("HTTP status code 600 outside 100..=599".into()),
        ),
        (
            ProcessExit::Exited(ExitCode::const_new::<28>()),
            "\n200",
            Error::TimedOut("curl operation timed out".into()),
        ),
        (
            ProcessExit::Exited(ExitCode::const_new::<7>()),
            "\n200",
            Error::IoFailed("curl exit code 7".into()),
        ),
        (ProcessExit::Signaled, "\n200", Error::IoFailed("curl terminated by signal".into())),
    ] {
        let mut curl = CurlHttpTransport::with_clock(Script::new(x), Clock::default());
        curl.runner_mut().child.poll = Ok(Some(ProcessOutput::new(exit, raw, &x.secret)));
        check(curl.post_json(&x.request) == Err(error), "curl framing or exit")?;
    }
    if seed.is_multiple_of(32) {
        let mut curl = CurlHttpTransport::with_clock(Script::new(x), Clock::default());
        let body = "x".repeat(4_194_305);
        curl.runner_mut().child.poll =
            Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, format!("{body}\n200"), "")));
        check(
            curl.post_json(&x.request)
                == Err(Error::InvalidResponse(
                    "HTTP response body invalid: byte length 4194305 is out of allowed range"
                        .into(),
                )),
            "oversize response",
        )?;
    }
    Ok(())
}

fn mapped(
    failure: Failure,
    expected: &Error,
    ownership: Ownership,
    response: &HttpResponse,
) -> Check {
    match (failure, ownership) {
        (Failure::Terminal(error), Ownership::Terminal)
        | (Failure::Unconfirmed { error, stop_handle: None }, Ownership::Missing) => {
            check(error == *expected, "mapped error")
        }
        (Failure::Unconfirmed { error, stop_handle: Some(mut handle) }, Ownership::Retained) => {
            check(
                error == *expected
                    && format!("{handle:?}") == "BoxedSpawnedHttpRequest(..)"
                    && handle.poll_stop_status() == Status::StillRunning
                    && handle.poll_stop_status_after_cancel_exhaustion() == Status::Inconclusive
                    && handle.try_poll() == Ok(Some(response.clone()))
                    && handle.cancel() == Ok(()),
                "retained process",
            )
        }
        (Failure::Terminal(_), Ownership::Missing | Ownership::Retained)
        | (
            Failure::Unconfirmed { stop_handle: None, .. },
            Ownership::Terminal | Ownership::Retained,
        )
        | (
            Failure::Unconfirmed { stop_handle: Some(_), .. },
            Ownership::Terminal | Ownership::Missing,
        ) => Err("termination ownership"),
    }
}

fn errors(x: &Exchange) -> Check {
    for (fault, expected) in [
        (
            Fault::SpawnFailed { program: "curl".into(), detail: x.secret.clone() },
            Error::IoFailed("curl process failed to spawn".into()),
        ),
        (Fault::IoFailed(x.secret.clone()), Error::IoFailed("curl process I/O failed".into())),
        (
            Fault::TimedOut { timeout: Seconds::MAX },
            Error::TimedOut("curl process exceeded wall-clock timeout".into()),
        ),
        (Fault::NoScriptedResponse, Error::IoFailed("curl runner had no scripted response".into())),
        (
            Fault::UnconfirmedTermination("busy".into()),
            Error::UnconfirmedTermination("curl process termination unconfirmed: busy".into()),
        ),
    ] {
        let mut script = Script::new(x);
        script.child.poll = Err(fault.clone());
        let mut curl = CurlHttpTransport::with_clock(script, Clock::default());
        let mut handle = curl.spawn_post_json(&x.request).map_err(|_| "spawn for poll")?;
        check(
            handle.try_poll() == Err(expected.clone()) && handle.cancel() == Ok(()),
            "poll error",
        )?;
        let mut script = Script::new(x);
        script.child.poll = Ok(None);
        script.child.kill = Err(fault.clone());
        let mut pending = CurlHttpTransport::with_clock(script, Clock::default());
        let mut handle = pending.spawn_post_json(&x.request).map_err(|_| "spawn for kill")?;
        check(
            handle.try_poll() == Ok(None) && handle.cancel() == Err(expected.clone()),
            "kill error",
        )?;
        curl.runner_mut().call = None;
        check(curl.post_json(&x.request) == Err(expected.clone()), "sync process error")?;
        for ownership in [Ownership::Terminal, Ownership::Missing, Ownership::Retained] {
            let mut script = Script::new(x);
            script.failure = Some((fault.clone(), ownership));
            let mut curl = CurlHttpTransport::with_clock(script, Clock::default());
            let want = match (&fault, ownership) {
                (Fault::UnconfirmedTermination(_), Ownership::Terminal) => Ownership::Missing,
                (
                    Fault::SpawnFailed { .. }
                    | Fault::IoFailed(_)
                    | Fault::TimedOut { .. }
                    | Fault::NoScriptedResponse
                    | Fault::IncompleteOutput(_)
                    | Fault::TooManyOrphans
                    | Fault::RunnerPanicked,
                    _,
                )
                | (Fault::UnconfirmedTermination(_), Ownership::Missing | Ownership::Retained) => {
                    ownership
                }
            };
            let sync = curl
                .post_json_with_stop_handle(&x.request, None, None)
                .err()
                .ok_or("lost sync failure")?;
            mapped(sync, &expected, want, &x.response)?;
            curl.runner_mut().call = None;
            let spawned = curl
                .spawn_post_json_with_stop_handle(&x.request, Some(x.budget))
                .err()
                .ok_or("lost spawn failure")?;
            mapped(spawned, &expected, want, &x.response)?;
        }
    }
    Ok(())
}

fn witness(spec: &CommandSpec) -> Check<ConfirmedTermination> {
    let runner =
        FakeProcessRunner::with_responses([Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", ""))]);
    let mut child = ThreadedProcessSpawner::new(runner).spawn(spec).map_err(|_| "witness spawn")?;
    super::workers::until(|| child.poll_stop_status().termination())
}

fn stops(x: &Exchange) -> Check {
    let mut curl = CurlHttpTransport::with_clock(Script::new(x), Clock::default());
    curl.runner_mut().child.poll = Ok(None);
    let mut handle = curl.spawn_post_json(&x.request).map_err(|_| "pending spawn")?;
    check(handle.try_poll() == Ok(None) && handle.cancel() == Ok(()), "pending poll")?;
    let termination = witness(&curl.runner().call.as_ref().ok_or("witness spec")?.spec)?;
    let output =
        ProcessOutput::new(ProcessExit::SUCCESS, format!("{}\n200", x.response.body.as_str()), "");
    for (stop, status) in [
        (Stop::ConfirmedStopped(termination), Status::ConfirmedStopped),
        (
            Stop::ConfirmedWithOutput { output, termination },
            Status::ConfirmedWithResponse(x.response.clone()),
        ),
        (
            Stop::ConfirmedWithOutput {
                output: ProcessOutput::new(ProcessExit::SUCCESS, "bad", ""),
                termination,
            },
            Status::ConfirmedStopped,
        ),
    ] {
        curl.runner_mut().call = None;
        curl.runner_mut().child.stop = stop.clone();
        curl.runner_mut().child.exhausted = Stop::StillRunning;
        let mut handle = curl.spawn_post_json(&x.request).map_err(|_| "stop spawn")?;
        check(
            handle.poll_stop_status() == status
                && handle.poll_stop_status_after_cancel_exhaustion() == Status::StillRunning,
            "process stop mapping",
        )?;
        curl.runner_mut().call = None;
        curl.runner_mut().child.stop = Stop::StillRunning;
        curl.runner_mut().child.exhausted = stop;
        let mut handle = curl.spawn_post_json(&x.request).map_err(|_| "exhausted spawn")?;
        check(
            handle.poll_stop_status() == Status::StillRunning
                && handle.poll_stop_status_after_cancel_exhaustion() == status,
            "exhausted stop mapping",
        )?;
    }
    Ok(())
}

pub(super) fn run(x: &Exchange, seed: u64) -> Check {
    dispatches(x)?;
    security(x)?;
    outputs(x, seed)?;
    errors(x)?;
    stops(x)
}

#[test]
fn transport_contract_curl_rejects_corrupt_process_observations() -> Check {
    let seed = 19;
    let x = super::generate(seed).map_err(|_| "seed=19 case=fixture")?;
    let mut curl = CurlHttpTransport::with_clock(Script::new(&x), Clock::default());
    assert!(
        response_matches(&x.response, 201, x.response.body.as_str()).is_err(),
        "seed={seed} case=status"
    );
    assert!(response_matches(&x.response, 200, "changed").is_err(), "seed={seed} case=body");
    assert_eq!(
        curl.post_json_with_budget(&x.request, 1001),
        Ok(x.response.clone()),
        "seed={seed} case=response"
    );
    let call = curl.runner().call.as_ref().ok_or("seed=19 case=dispatch")?;
    assert_eq!(verify(call, &x.config, 1001, false), Ok(()), "seed={seed} case=control");
    let mut wrong = call.clone();
    wrong.budget = Some(1000);
    assert_eq!(
        verify(&wrong, &x.config, 1001, false),
        Err("curl process limits"),
        "seed={seed} case=budget"
    );
    wrong = call.clone();
    wrong.timeout = Some(Seconds::const_new::<1>());
    assert_eq!(
        verify(&wrong, &x.config, 1001, false),
        Err("curl process limits"),
        "seed={seed} case=ceiling"
    );
    wrong = call.clone();
    wrong.policy = ChildEnvPolicy::minimal();
    assert!(verify(&wrong, &x.config, 1001, false).is_err(), "seed={seed} case=policy");
    assert!(verify(call, &x.config, 1001, true).is_err(), "seed={seed} case=cancel flag");
    assert_eq!(verify(call, "", 1001, false), Err("curl stdin"), "seed={seed} case=stdin");
    assert_eq!(verify(call, &x.config, 1000, false), Err("curl argv"), "seed={seed} case=max-time");
    let error = Error::IoFailed("expected".into());
    assert_eq!(
        mapped(Failure::Terminal(error.clone()), &error, Ownership::Missing, &x.response),
        Err("termination ownership"),
        "seed={seed} case=ownership"
    );
    assert_eq!(
        mapped(
            Failure::Terminal(Error::NoScriptedResponse),
            &error,
            Ownership::Terminal,
            &x.response
        ),
        Err("mapped error"),
        "seed={seed} case=error"
    );
    Ok(())
}
