//! `service down`: stop the services the patterns select.

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::registry::Registration;
use crate::termination::Termination;
use crate::{DispatchPorts, ServiceEnd, load_workspace, service_down, services};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command.about("Stop services in the matched scopes").arg(
        Arg::new("patterns")
            .value_name("PATTERNS")
            .required(true)
            .num_args(1..)
            .action(ArgAction::Append)
            .help("The services to stop, as <scope>/<service> patterns"),
    )
}

/// What the arguments ask for.
#[derive(Debug, PartialEq, Eq)]
struct Params {
    patterns: Vec<String>,
}

fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let patterns = arguments::repeated::<String>(matches, "patterns")?;
    Ok(Params {
        patterns: patterns.into_iter().cloned().collect(),
    })
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let params = match params(matches) {
        Ok(params) => params,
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
    ending(service_down(&ports, &mut diagnostics, &params.patterns))
}

/// How the invocation ends on what the domain entry answered; the entry has written all there is to say.
fn ending(end: ServiceEnd) -> Termination {
    match end {
        ServiceEnd::Success => Termination::Success,
        ServiceEnd::Refused => Termination::Reported,
        ServiceEnd::Failed(code) => Termination::Provider(code),
        ServiceEnd::Aborted => Termination::Aborted { interrupted: true },
        ServiceEnd::Interrupted => Termination::Interrupted,
        ServiceEnd::BrokenPipe => Termination::BrokenPipe,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("down").no_binary_name(true)).try_get_matches_from(arguments)
    }

    #[test]
    fn the_patterns_come_in_order() {
        args(clap::Command::new("down")).debug_assert();
        let matches = parsed(&["alpha/api", "workspace"]).expect("accepted by the parser");

        assert_eq!(
            params(&matches).expect("parameters"),
            Params {
                patterns: vec!["alpha/api".to_owned(), "workspace".to_owned()],
            }
        );
    }

    #[test]
    fn a_pattern_is_required() {
        let error = parsed(&[]).expect_err("refused by the parser");

        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn each_answer_of_the_entry_is_its_ending() {
        assert!(matches!(ending(ServiceEnd::Success), Termination::Success));
        assert!(matches!(ending(ServiceEnd::Refused), Termination::Reported));
        assert!(matches!(
            ending(ServiceEnd::Failed(3)),
            Termination::Provider(3)
        ));
        assert!(matches!(
            ending(ServiceEnd::Aborted),
            Termination::Aborted { interrupted: true }
        ));
    }
}
