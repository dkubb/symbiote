//! Route resolution, steered prompt rendering, command preparation, and CLI output translation.

use std::collections::VecDeque;
use std::io;

use symbiote_atlas::PatternId;
use symbiote_kernel::JobId;
use symbiote_provider_contract::{ParseError, PromptText, parse_provider_response};
use symbiote_runtime::{
    DispatchedJob, ProducerProvenance, ProviderName, RecordedProducer, SteeringGuidance,
    WorkerReport,
};

use super::diagnostics::{
    CliFailureDiagnostic, CliFailureKind, CompletedTelemetryCache, FailureDiagnosticCache,
    diagnostic_from_process_error, make_summary_detail,
};
use super::live_process::CompletedCliJob;
use super::schema_temp::CodexSchemaTempFile;
use crate::answer_rule::{AnswerJudgement, AnswerRule, RefusedAnswer};
use crate::provider::{
    CliGatewayError, CliProviderConfig, CliProviderKind, build_codex_command_spec,
    build_command_spec, extract_cli_assistant_text,
};
use crate::routing::{
    CapabilityTaskRouter, CliTaskRoute, SyntheticOutcome, TaskRoute, UnroutedJobPolicy,
    render_routed_job_prompt_for_profile,
};
use crate::runner::{CliTimeoutSecs, CommandSpec, ProcessError, ProcessOutput, WorkingDir};

pub(super) enum ResolvedCliRoute<'a> {
    Synthetic(&'a SyntheticOutcome),
    Cli(Option<&'a CliTaskRoute>),
    UnroutedFailClosed,
}

pub(super) fn resolve_cli_route<'a>(
    task_router: &'a CapabilityTaskRouter,
    job: &DispatchedJob<String>,
) -> ResolvedCliRoute<'a> {
    match task_router.get_for_job(job) {
        Some(TaskRoute::Synthetic(outcome)) => ResolvedCliRoute::Synthetic(outcome),
        Some(TaskRoute::Cli(route)) => ResolvedCliRoute::Cli(Some(route)),
        None => {
            if task_router.unrouted_policy() == UnroutedJobPolicy::FailClosed {
                ResolvedCliRoute::UnroutedFailClosed
            } else {
                ResolvedCliRoute::Cli(None)
            }
        }
    }
}

#[derive(Debug)]
pub(super) enum PreparedPrompt {
    Agy { prompt: PromptText, spec: CommandSpec },
    Codex { prompt: PromptText, working_dir: Option<WorkingDir> },
}

impl PreparedPrompt {
    fn into_prompt(self) -> PromptText {
        match self {
            Self::Agy { prompt, .. } | Self::Codex { prompt, .. } => prompt,
        }
    }

    fn first_ask(&self) -> FirstAsk {
        match self {
            Self::Agy { prompt, spec } => {
                FirstAsk { prompt: prompt.clone(), working_dir: spec.working_dir.clone() }
            }
            Self::Codex { prompt, working_dir } => {
                FirstAsk { prompt: prompt.clone(), working_dir: working_dir.clone() }
            }
        }
    }
}

fn prepare_prompt_for_provider(
    config: &CliProviderConfig,
    prompt: PromptText,
    working_dir: Option<WorkingDir>,
) -> Result<PreparedPrompt, CliFailureDiagnostic> {
    match config.provider {
        CliProviderKind::Agy => {
            let mut spec = build_command_spec(config, &prompt)
                .map_err(CliFailureDiagnostic::from_command_spec_error)?;
            if let Some(dir) = working_dir {
                spec.working_dir = Some(dir);
            }
            Ok(PreparedPrompt::Agy { prompt, spec })
        }
        CliProviderKind::Codex => Ok(PreparedPrompt::Codex { prompt, working_dir }),
    }
}

/// What a `Job` will run, fixed when it is dispatched.
///
/// It holds the finished prompt, not the parts it is made of, so nothing that changes on the
/// worker after dispatch can change the prompt that is sent.
#[derive(Debug)]
pub(super) enum RenderedCliJob {
    Synthetic(SyntheticOutcome),
    Prompt { prepared: PreparedPrompt, instructions: Option<PromptText>, answer_rule: AnswerRule },
    Refused(CliFailureDiagnostic),
}

impl RenderedCliJob {
    pub(super) const fn answer_rule(&self) -> AnswerRule {
        match self {
            Self::Prompt { answer_rule, .. } => *answer_rule,
            Self::Synthetic(_) | Self::Refused(_) => AnswerRule::AnyOutcome,
        }
    }

    /// Return the first-attempt prompt state if this job's [`AnswerRule`] can refuse an outcome.
    pub(super) fn first_ask(&self) -> Option<FirstAsk> {
        match self {
            Self::Prompt { prepared, answer_rule: AnswerRule::DoneOrNotDone, .. } => {
                Some(prepared.first_ask())
            }
            Self::Prompt { answer_rule: AnswerRule::AnyOutcome, .. }
            | Self::Synthetic(_)
            | Self::Refused(_) => None,
        }
    }
}

/// First prompt state of a `Job`, consumed to build at most one correction retry.
#[derive(Debug)]
pub(super) struct FirstAsk {
    pub(super) prompt: PromptText,
    pub(super) working_dir: Option<WorkingDir>,
}

impl FirstAsk {
    /// Build the one-time correction attempt after `refused`, or `None` if it exceeds
    /// the target provider's prompt byte bound.
    pub(super) fn again(
        self,
        config: &CliProviderConfig,
        refused: &RefusedAnswer,
    ) -> Option<RenderedCliJob> {
        let prompt = refused.correct(&self.prompt)?;
        let prepared = prepare_prompt_for_provider(config, prompt, self.working_dir).ok()?;
        Some(RenderedCliJob::Prompt {
            prepared,
            instructions: None,
            answer_rule: AnswerRule::DoneOrNotDone,
        })
    }
}

/// Provider wire format and policies for interpreting a stopped process.
#[derive(Debug, Clone, Copy)]
pub(super) struct AnswerFormat {
    pub(super) provider: CliProviderKind,
    pub(super) rule: AnswerRule,
    pub(super) mode: crate::CliExecutionMode,
}

pub(super) enum PreparedCliJob {
    Synthetic(SyntheticOutcome),
    Command { spec: CommandSpec, schema_file: Option<CodexSchemaTempFile> },
}

pub(super) fn enqueue_completed_cli_job(
    failure_diagnostics: &mut FailureDiagnosticCache,
    completed_telemetry: &mut CompletedTelemetryCache,
    reports: &mut VecDeque<WorkerReport<String>>,
    done: CompletedCliJob,
) {
    if let Some(diag) = done.diagnostic {
        failure_diagnostics.record(done.job_id, diag);
    }
    if let Some(telemetry) = done.telemetry {
        completed_telemetry.record(telemetry);
    }
    reports.push_back(done.report);
    if let Some(follow_up) = done.follow_up {
        reports.push_back(follow_up);
    }
}

fn quote_steering_entry(raw: &str) -> Option<String> {
    if let Some(quoted) = PromptText::quote_control_text(raw) {
        return Some(quoted);
    }
    if !raw.contains('\n') {
        return None;
    }
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            '\n' => out.push_str(r"\n"),
            '\t' => out.push_str(r"\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    Some(out)
}

pub(super) fn append_steering_guidance(
    mut rendered: String,
    steering: &[SteeringGuidance],
) -> String {
    if steering.is_empty() {
        return rendered;
    }
    rendered.push_str("\n\n## Operator Steering Guidance\n");
    for entry in steering {
        if let Some(quoted) = quote_steering_entry(entry.as_str()) {
            rendered.push_str("* (quoted) ");
            rendered.push_str(&quoted);
        } else {
            rendered.push_str("- ");
            rendered.push_str(entry.as_str());
        }
        rendered.push('\n');
    }
    rendered
}

pub(super) fn render_steered_prompt(
    config: &CliProviderConfig,
    catalog_ids: &[PatternId],
    instructions: Option<&PromptText>,
    job: &DispatchedJob<String>,
    answer_rule: AnswerRule,
    steering: &[SteeringGuidance],
) -> String {
    let profile = config.provider.schema_profile();
    let mut prompt = render_routed_job_prompt_for_profile(job, catalog_ids, instructions, profile);
    answer_rule.append_to(&mut prompt);
    append_steering_guidance(prompt, steering)
}

pub(super) fn render_cli_job(
    config: &CliProviderConfig,
    catalog_ids: &[PatternId],
    task_router: &CapabilityTaskRouter,
    job: &DispatchedJob<String>,
    steering: &[SteeringGuidance],
) -> RenderedCliJob {
    let refused = |kind| RenderedCliJob::Refused(CliFailureDiagnostic::from_kind(kind, None));
    let (instructions, working_dir, answer_rule) = match resolve_cli_route(task_router, job) {
        ResolvedCliRoute::Synthetic(outcome) => return RenderedCliJob::Synthetic(outcome.clone()),
        ResolvedCliRoute::Cli(Some(cli_route)) => {
            (cli_route.instructions(), cli_route.working_dir().cloned(), cli_route.answer_rule())
        }
        ResolvedCliRoute::Cli(None) => (None, None, AnswerRule::AnyOutcome),
        ResolvedCliRoute::UnroutedFailClosed => return refused(CliFailureKind::UnroutedJob),
    };
    let rendered =
        render_steered_prompt(config, catalog_ids, instructions, job, answer_rule, steering);
    match PromptText::try_new(rendered) {
        Err(err) => RenderedCliJob::Refused(CliFailureDiagnostic::from_prompt_error(err)),
        Ok(prompt) => match prepare_prompt_for_provider(config, prompt, working_dir) {
            Ok(prepared) => RenderedCliJob::Prompt {
                prepared,
                instructions: instructions.cloned(),
                answer_rule,
            },
            Err(diag) => RenderedCliJob::Refused(diag),
        },
    }
}

pub(super) fn prepare_cli_job(
    config: &CliProviderConfig,
    rendered: RenderedCliJob,
    create_schema: &mut dyn FnMut() -> io::Result<CodexSchemaTempFile>,
) -> Result<PreparedCliJob, CliFailureDiagnostic> {
    let prepared = match rendered {
        RenderedCliJob::Synthetic(outcome) => return Ok(PreparedCliJob::Synthetic(outcome)),
        RenderedCliJob::Prompt { prepared, .. } => prepared,
        RenderedCliJob::Refused(diagnostic) => return Err(diagnostic),
    };

    match prepared {
        PreparedPrompt::Agy { spec, .. } => Ok(PreparedCliJob::Command { spec, schema_file: None }),
        PreparedPrompt::Codex { prompt, working_dir } => {
            let schema_file = Some(create_schema().map_err(|err| {
                diagnostic_from_process_error(&ProcessError::IoFailed(err.to_string()))
            })?);
            let mut spec = build_codex_command_spec(
                config,
                &prompt,
                schema_file.as_ref().map(CodexSchemaTempFile::arg),
            );
            if let Some(dir) = working_dir {
                spec.working_dir = Some(dir);
            }
            Ok(PreparedCliJob::Command { spec, schema_file })
        }
    }
}

pub(super) fn build_cli_producer_provenance(
    config: &CliProviderConfig,
    catalog_ids: &[PatternId],
    task_router: &CapabilityTaskRouter,
    job: &DispatchedJob<String>,
    steering: &[SteeringGuidance],
) -> ProducerProvenance {
    let RenderedCliJob::Prompt { prepared, instructions, .. } =
        render_cli_job(config, catalog_ids, task_router, job, steering)
    else {
        return ProducerProvenance::Synthetic;
    };
    let prompt = prepared.into_prompt();
    ProviderName::try_new(config.provider.as_str().to_owned()).map_or(
        ProducerProvenance::Synthetic,
        |provider| {
            let standing_instructions = instructions.map(|text| text.into_inner().into_bytes());
            ProducerProvenance::Recorded(RecordedProducer::new(
                provider,
                config.model.clone(),
                standing_instructions,
                prompt.into_inner().into_bytes(),
            ))
        },
    )
}

pub(super) fn synthetic_report(
    job_id: JobId,
    synthetic: &SyntheticOutcome,
) -> WorkerReport<String> {
    WorkerReport::Succeeded {
        job: job_id,
        outcome: synthetic.outcome(),
        context_delta: synthetic.context_delta().items().to_vec(),
        expansion: None,
    }
}

pub(super) fn translate_cli_output(
    format: AnswerFormat,
    job_id: JobId,
    output: &ProcessOutput,
) -> CompletedCliJob {
    if let Some(failed_exit) = output.exit.into_failed() {
        let detail = make_summary_detail(&failed_exit.to_string());
        let diag = CliFailureDiagnostic::process_exit(failed_exit, detail);
        return CompletedCliJob::failed(job_id, diag);
    }

    let assistant_text = match extract_cli_assistant_text(format.provider, &output.stdout) {
        Ok(text) => text,
        Err(CliGatewayError::ProviderReportedError(_)) => {
            let diag = CliFailureDiagnostic::from_kind(CliFailureKind::ProviderError, None);
            return CompletedCliJob::failed(job_id, diag);
        }
        Err(CliGatewayError::EmptyOutput) => {
            let diag = CliFailureDiagnostic::from_kind(CliFailureKind::EmptyOutput, None);
            return CompletedCliJob::failed(job_id, diag);
        }
        Err(CliGatewayError::MalformedProviderOutput(detail)) => {
            let diag = CliFailureDiagnostic::from_kind(
                CliFailureKind::MalformedOutput,
                make_summary_detail(&detail),
            );
            return CompletedCliJob::failed(job_id, diag);
        }
        Err(CliGatewayError::MissingAssistantText) => {
            let diag = CliFailureDiagnostic::from_kind(CliFailureKind::MissingAssistantText, None);
            return CompletedCliJob::failed(job_id, diag);
        }
    };

    let parsed = parse_provider_response(&assistant_text);
    let outcome = match &parsed {
        Ok(answer) => Some(answer.outcome.as_u16()),
        Err(ParseError::InvalidOutcome(raw)) => Some(*raw),
        Err(_) => None,
    };
    if let Some(outcome) = outcome {
        let detail = make_summary_detail(&format!("the provider answered `outcome` {outcome}"));
        match format.rule.judge(outcome) {
            AnswerJudgement::Accepted => {}
            AnswerJudgement::NotDone => {
                let diag = CliFailureDiagnostic::from_kind(CliFailureKind::ProviderError, detail);
                return CompletedCliJob {
                    report: WorkerReport::NotDone { job: job_id },
                    ..CompletedCliJob::failed(job_id, diag)
                };
            }
            AnswerJudgement::Refused => {
                let diag =
                    CliFailureDiagnostic::from_kind(CliFailureKind::ValidationRejected, detail);
                let refused = Some(RefusedAnswer { outcome, text: assistant_text });
                return CompletedCliJob { refused, ..CompletedCliJob::failed(job_id, diag) };
            }
        }
    }

    match parsed {
        Ok(parsed) => CompletedCliJob {
            job_id,
            report: WorkerReport::Succeeded {
                job: job_id,
                outcome: parsed.outcome,
                context_delta: parsed.context_delta.items().to_vec(),
                expansion: parsed.expansion,
            },
            follow_up: None,
            diagnostic: None,
            telemetry: None,
            refused: None,
        },
        Err(err) => {
            let detail = make_summary_detail(&err.redacted_summary());
            let diag = CliFailureDiagnostic::from_kind(CliFailureKind::ValidationRejected, detail);
            CompletedCliJob::failed(job_id, diag)
        }
    }
}

pub(super) fn effective_cli_timeout(
    config_timeout: CliTimeoutSecs,
    runner_cap: Option<CliTimeoutSecs>,
) -> CliTimeoutSecs {
    match runner_cap {
        Some(cap) if cap < config_timeout => cap,
        _ => config_timeout,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/worker_prepare.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/worker_prepare.rs"]
mod proptests;
