//! `service status`: the state of the services the patterns select.

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::registry::Registration;
use crate::termination::Termination;
use crate::{DispatchPorts, ServiceEnd, load_workspace, service_status, services};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Report the state of matched services")
        .arg(
            Arg::new("patterns")
                .value_name("PATTERNS")
                .num_args(1..)
                .action(ArgAction::Append)
                .help("The services to report, as <scope>/<service> patterns; every one when none is given"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print the result as one JSON document"),
        )
}

/// What the arguments ask for.
#[derive(Debug, PartialEq, Eq)]
struct Params {
    patterns: Vec<String>,
    json: bool,
}

fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let patterns = arguments::repeated::<String>(matches, "patterns")?;
    Ok(Params {
        patterns: patterns.into_iter().cloned().collect(),
        json: matches.get_flag("json"),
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
    ending(service_status(
        &ports,
        &mut diagnostics,
        &params.patterns,
        params.json,
        &mut *cx.out,
    ))
}

/// How the invocation ends on what the domain entry answered; the entry has written all there is to say.
fn ending(end: ServiceEnd) -> Termination {
    match end {
        ServiceEnd::Success => Termination::Success,
        ServiceEnd::Refused => Termination::Reported,
        ServiceEnd::Failed(code) => Termination::Provider(code),
        ServiceEnd::Interrupted => Termination::Interrupted,
        ServiceEnd::BrokenPipe => Termination::BrokenPipe,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(arguments: &[&str]) -> Params {
        let matches = args(clap::Command::new("status").no_binary_name(true))
            .try_get_matches_from(arguments)
            .expect("accepted by the parser");
        params(&matches).expect("parameters")
    }

    #[test]
    fn no_argument_asks_for_every_service_in_text() {
        args(clap::Command::new("status")).debug_assert();

        assert_eq!(
            read(&[]),
            Params {
                patterns: Vec::new(),
                json: false,
            }
        );
    }

    #[test]
    fn the_patterns_come_in_order_with_the_json_flag() {
        assert_eq!(
            read(&["alpha/api", "--json", "workspace"]),
            Params {
                patterns: vec!["alpha/api".to_owned(), "workspace".to_owned()],
                json: true,
            }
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
            ending(ServiceEnd::Interrupted),
            Termination::Interrupted
        ));
        assert!(matches!(
            ending(ServiceEnd::BrokenPipe),
            Termination::BrokenPipe
        ));
    }
}
