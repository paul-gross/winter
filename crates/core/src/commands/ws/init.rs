//! `ws init`: reconcile source checkouts, standalones, and managed workspace content; with a target, one feature
//! environment; or with `--all`, the workspace and every feature environment found.

use clap::{Arg, ArgAction, ArgMatches};

use crate::bootstrap::{self, BootstrapError, InitEvent, TextStream};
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
const ALL: &str = "all";

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Reconcile the workspace's repositories, one feature environment, or with --all everything")
        .arg(
            Arg::new(TARGET)
                .value_name("TARGET")
                .help("The feature environment to create or reconcile"),
        )
        .arg(
            Arg::new(ALL)
                .long("all")
                .action(ArgAction::SetTrue)
                .help("Reconcile the workspace and every feature environment found"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print each event as one line of JSON"),
        )
}

/// The rule of option combination that the arguments break.
fn broken_rule(matches: &ArgMatches) -> Option<BootstrapError> {
    (matches.contains_id(TARGET) && matches.get_flag(ALL)).then_some(BootstrapError::TargetWithAll)
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    if let Some(error) = broken_rule(matches) {
        return Termination::Command(Box::new(CommandError::Bootstrap(error)));
    }
    let target = matches.get_one::<String>(TARGET);
    let all = matches.get_flag(ALL);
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
    let (env, start) = (cx.env, cx.cwd);
    let reconciled = match target {
        Some(name) => env_create::init_env(&ports, env, &mut diagnostics, start, name, &mut sink),
        None if all => {
            env_create::init_all(&ports, env, cx.homes, &mut diagnostics, start, &mut sink)
        }
        None => bootstrap::reconcile(&ports, env, cx.homes, &mut diagnostics, start, &mut sink)
            .map_err(EnvInitError::from),
    };
    let ended = match reconciled {
        Ok(ended) => ended,
        Err(EnvInitError::Config(error)) => return Termination::Config(error),
        Err(EnvInitError::EnvName(error)) => {
            return Termination::Command(Box::new(CommandError::EnvName(error)));
        }
        Err(EnvInitError::Refused(error)) => {
            return Termination::Command(Box::new(CommandError::Bootstrap(error)));
        }
        Err(EnvInitError::Repo(error)) => return Termination::Repo(error),
        Err(EnvInitError::Internal(error)) => return Termination::Internal(error),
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
        let every = parsed(&["--all", "--json"]).expect("every environment");
        assert!(every.get_flag(ALL) && every.get_flag("json"));
    }

    #[test]
    fn a_target_with_all_breaks_a_combination_rule() {
        for arguments in [&[][..], &["alpha"], &["--all"], &["workspace"]] {
            let matches = parsed(arguments).expect("one form");
            assert!(broken_rule(&matches).is_none(), "{arguments:?}");
        }
        for target in ["alpha", "workspace"] {
            let matches = parsed(&[target, "--all"]).expect("both forms");
            assert!(
                matches!(broken_rule(&matches), Some(BootstrapError::TargetWithAll)),
                "{target}"
            );
        }
    }
}
