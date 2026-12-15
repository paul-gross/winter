//! Shared reconciliation reporting for workspace setup and environment creation.

use crate::bootstrap::{self, InitEvent, TextStream};
use crate::context::Context;
use crate::diagnostics::{self, Diagnostics};
use crate::env_create::{self, EnvInitError};
use crate::output;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::termination::{CommandError, Termination};

pub(crate) enum Target<'a> {
    Workspace,
    All,
    Environment(&'a str),
}

pub(crate) fn run(cx: &mut Context<'_>, target: Target<'_>, json: bool) -> Termination {
    let ports = Ports {
        files: cx.files,
        writer: cx.file_writer,
        programs: cx.programs,
        tracer: cx.tracer,
    };
    let mut diagnostics = Diagnostics {
        err: &mut *cx.err,
        log: cx.log,
    };
    let mut results = output::Results::new(&mut *cx.out);
    let mut sink = |event: &InitEvent, diagnostics: &mut Diagnostics<'_>| {
        if json {
            return results.event(&bootstrap::document(event));
        }
        match bootstrap::text(event) {
            Some((TextStream::Stdout, line)) => results.line(&line)?,
            Some((TextStream::Stderr, line)) => diagnostics::notice(diagnostics.err, &line),
            None => {}
        }
        Ok(())
    };
    let (env, start) = (cx.env, cx.cwd);
    let reconciled = match target {
        Target::Environment(name) => {
            env_create::init_env(&ports, env, &mut diagnostics, start, name, &mut sink)
        }
        Target::All => {
            env_create::init_all(&ports, env, cx.homes, &mut diagnostics, start, &mut sink)
        }
        Target::Workspace => {
            bootstrap::reconcile(&ports, env, cx.homes, &mut diagnostics, start, &mut sink)
                .map_err(EnvInitError::from)
        }
    };
    match reconciled {
        Ok(RunEnd::Completed { success: true }) => Termination::Success,
        Ok(RunEnd::Completed { success: false }) => Termination::Reported,
        Ok(RunEnd::Stopped(termination)) => termination,
        Err(EnvInitError::Config(error)) => Termination::Config(error),
        Err(EnvInitError::EnvName(error)) => {
            Termination::Command(Box::new(CommandError::EnvName(error)))
        }
        Err(EnvInitError::Refused(error)) => {
            Termination::Command(Box::new(CommandError::Bootstrap(error)))
        }
        Err(EnvInitError::Repo(error)) => Termination::Repo(error),
        Err(EnvInitError::Internal(error)) => Termination::Internal(error),
    }
}
