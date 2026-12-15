//! Reconcile the workspace and, optionally, every feature environment.

use clap::{Arg, ArgAction, ArgMatches};

use crate::bootstrap_command::{self, Target};
use crate::context::Context;
use crate::registry::Registration;
use crate::termination::Termination;

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Reconcile workspace repositories and managed content")
        .arg(
            Arg::new("all")
                .long("all")
                .action(ArgAction::SetTrue)
                .help("Also reconcile every feature environment found"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print each event as one line of JSON"),
        )
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let target = if matches.get_flag("all") {
        Target::All
    } else {
        Target::Workspace
    };
    bootstrap_command::run(cx, target, matches.get_flag("json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("setup").no_binary_name(true)).try_get_matches_from(arguments)
    }

    #[test]
    fn arguments_accept_all_and_json_but_no_target() {
        args(clap::Command::new("setup")).debug_assert();
        let workspace = parsed(&[]).expect("workspace setup");
        assert!(!workspace.get_flag("all") && !workspace.get_flag("json"));
        let every = parsed(&["--all", "--json"]).expect("every environment");
        assert!(every.get_flag("all") && every.get_flag("json"));
        assert!(parsed(&["alpha"]).is_err());
    }
}
