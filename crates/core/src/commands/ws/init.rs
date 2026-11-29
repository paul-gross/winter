//! `ws init`: reconcile source checkouts, standalones, and managed workspace content, or, with a target, one
//! feature environment.

use clap::{Arg, ArgAction, ArgMatches};

use crate::bootstrap::{self, BootstrapError, InitError, InitEvent, TextStream};
use crate::context::Context;
use crate::diagnostics::{self, Diagnostics};
use crate::env_create::{self, EnvInitError};
use crate::output;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::registry::Registration;
use crate::termination::{CommandError, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

const TARGET: &str = "target";

/// The name of the workspace service scope, which as a target is refused before anything is read.
const WORKSPACE_TARGET: &str = "workspace";

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Reconcile the workspace's repositories, or one feature environment")
        .arg(
            Arg::new(TARGET)
                .value_name("TARGET")
                .help("The feature environment to create or reconcile"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print each event as one line of JSON"),
        )
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let target = matches.get_one::<String>(TARGET);
    if target.is_some_and(|target| target == WORKSPACE_TARGET) {
        let refused = BootstrapError::WorkspaceTarget;
        return Termination::Command(Box::new(CommandError::Bootstrap(refused)));
    }
    let json = matches.get_flag("json");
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
    let ended = match target {
        Some(name) => {
            let (env, start) = (cx.env, cx.cwd);
            match env_create::init_env(&ports, env, &mut diagnostics, start, name, &mut sink) {
                Ok(ended) => ended,
                Err(EnvInitError::Config(error)) => return Termination::Config(error),
                Err(EnvInitError::EnvName(error)) => {
                    let refused = CommandError::EnvName(error);
                    return Termination::Command(Box::new(refused));
                }
            }
        }
        None => match bootstrap::reconcile(&ports, cx.env, &mut diagnostics, cx.cwd, &mut sink) {
            Ok(ended) => ended,
            Err(InitError::Config(error)) => return Termination::Config(error),
            Err(InitError::Internal(error)) => return Termination::Internal(error),
        },
    };
    match ended {
        RunEnd::Completed { success: true } => Termination::Success,
        RunEnd::Completed { success: false } => Termination::Reported,
        RunEnd::Stopped(termination) => termination,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("init").no_binary_name(true)).try_get_matches_from(arguments)
    }

    #[test]
    fn arguments_accept_an_optional_target_and_json() {
        args(clap::Command::new("init")).debug_assert();
        assert!(!parsed(&[]).expect("bare init").get_flag("json"));
        assert!(parsed(&["--json"]).expect("JSON init").get_flag("json"));
        let target = parsed(&["alpha", "--json"]).expect("one environment");
        assert_eq!(
            target.get_one::<String>(TARGET).map(String::as_str),
            Some("alpha")
        );
        assert!(target.get_flag("json"));
        assert_eq!(
            parsed(&["--all"]).expect_err("unsupported form").kind(),
            clap::error::ErrorKind::UnknownArgument
        );
    }
}
