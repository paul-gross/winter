//! `service restart`: restarts the services the patterns match.

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::registry::Registration;
use crate::termination::Termination;
use crate::{DispatchError, DispatchPorts, Restarted, load_workspace, service_restart, services};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command.about("Restart matched services").arg(
        Arg::new("patterns")
            .value_name("PATTERNS")
            .required(true)
            .num_args(1..)
            .action(ArgAction::Append)
            .help("The services to restart, as <scope>/<service> patterns"),
    )
}

fn params(matches: &ArgMatches) -> Result<Vec<String>, Termination> {
    let patterns = arguments::repeated::<String>(matches, "patterns")?;
    Ok(patterns.into_iter().cloned().collect())
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let patterns = match params(matches) {
        Ok(patterns) => patterns,
        Err(ending) => return ending,
    };
    let workspace = match load_workspace(cx.files, cx.cwd) {
        Ok(workspace) => workspace,
        Err(error) => return Termination::Config(Box::new(error)),
    };
    let providers = services::builtin();
    let ports = DispatchPorts {
        providers: &providers,
        workspace: &workspace,
        snapshot: cx.env,
        files: cx.files,
        host: cx.host,
        programs: cx.programs,
        interrupts: cx.interrupts,
    };
    let mut diagnostics = Diagnostics {
        err: &mut *cx.err,
        log: cx.log,
    };
    ending(service_restart(&ports, &mut diagnostics, &patterns))
}

/// How the invocation ends on what the domain entry answered; the entry has written all there is to say.
fn ending(answer: Result<Restarted, DispatchError>) -> Termination {
    match answer {
        Err(_) | Ok(Restarted::NoProvider | Restarted::Refused { .. }) => Termination::Reported,
        Ok(Restarted::Ran {
            interrupted: true, ..
        }) => Termination::Aborted { interrupted: true },
        Ok(Restarted::Ran { calls, .. }) => calls
            .iter()
            .find_map(|call| call.result.as_ref().err())
            .map_or(Termination::Success, |failure| {
                Termination::Provider(failure.exit.max(1))
            }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Backend, ProviderFailure, RestartCall};

    fn read(arguments: &[&str]) -> Result<Vec<String>, clap::error::ErrorKind> {
        args(clap::Command::new("restart").no_binary_name(true))
            .try_get_matches_from(arguments)
            .map(|matches| params(&matches).expect("parameters"))
            .map_err(|error| error.kind())
    }

    #[test]
    fn the_patterns_are_required_and_come_in_order() {
        args(clap::Command::new("restart")).debug_assert();

        assert_eq!(
            read(&[]),
            Err(clap::error::ErrorKind::MissingRequiredArgument)
        );
        assert_eq!(
            read(&["alpha/api", "b*"]),
            Ok(vec!["alpha/api".to_owned(), "b*".to_owned()])
        );
    }

    fn call(exit: Option<u8>) -> RestartCall {
        RestartCall {
            backend: Backend::Tmux,
            patterns: vec!["alpha/api".to_owned()],
            result: exit.map_or(Ok(()), |exit| {
                Err(ProviderFailure {
                    exit,
                    message: "it failed".to_owned(),
                })
            }),
        }
    }

    fn ran(calls: Vec<RestartCall>, interrupted: bool) -> Termination {
        ending(Ok(Restarted::Ran { calls, interrupted }))
    }

    #[test]
    fn a_refusal_in_any_form_is_already_reported() {
        let refused = Restarted::Refused {
            scope_failed: vec!["ghost".to_owned()],
            unmatched: Vec::new(),
        };
        let collision = DispatchError::Collision {
            service: "api".to_owned(),
            first: Backend::Docker,
            second: Backend::Tmux,
        };

        for answer in [Ok(Restarted::NoProvider), Ok(refused), Err(collision)] {
            assert!(matches!(ending(answer), Termination::Reported));
        }
    }

    #[test]
    fn the_calls_end_with_the_first_failures_code_which_is_never_0() {
        assert!(matches!(ran(Vec::new(), false), Termination::Success));
        assert!(matches!(ran(vec![call(None)], false), Termination::Success));
        assert!(matches!(
            ran(vec![call(None), call(Some(7)), call(Some(2))], false),
            Termination::Provider(7)
        ));
        assert!(matches!(
            ran(vec![call(Some(0))], false),
            Termination::Provider(1)
        ));
    }

    #[test]
    fn an_interrupt_is_aborted_whatever_the_calls_came_to() {
        assert!(matches!(
            ran(vec![call(Some(7))], true),
            Termination::Aborted { interrupted: true }
        ));
    }
}
