use std::path::Path;
use std::time::Duration;

use crate::merge_pr::{CommandOutput, CommandRunner, MergePrOutcome};

/// Use one runner type to measure the CLI dispatch paths across all fixtures.
pub(crate) fn run_and_print(
    cwd: &Path,
    args: &[String],
    runner: &mut dyn CommandRunner,
) -> Result<(), String> {
    crate::merge_pr::run_and_print(cwd, args, &mut TestRunner(runner))
}

pub(crate) fn run_with_runner(
    cwd: &Path,
    args: &[String],
    runner: &mut dyn CommandRunner,
) -> Result<MergePrOutcome, String> {
    crate::merge_pr::run_with_runner(cwd, args, &mut TestRunner(runner))
}

pub(crate) struct TestRunner<'a>(pub(crate) &'a mut dyn CommandRunner);

impl CommandRunner for TestRunner<'_> {
    fn run(&mut self, program: &str, args: &[&str], cwd: &Path) -> Result<CommandOutput, String> {
        self.0.run(program, args, cwd)
    }

    fn run_with_timeout(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        timeout: Duration,
    ) -> Result<CommandOutput, String> {
        self.0.run_with_timeout(program, args, cwd, timeout)
    }

    fn run_with_env(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        self.0.run_with_env(program, args, cwd, envs)
    }
}
