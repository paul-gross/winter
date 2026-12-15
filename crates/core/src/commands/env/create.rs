//! Create or reconcile one feature environment.

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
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
        .about("Create or reconcile one feature environment")
        .arg(
            Arg::new("name")
                .value_name("NAME")
                .required(true)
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
    let name = match arguments::required::<String>(matches, "name") {
        Ok(name) => name,
        Err(ending) => return ending,
    };
    bootstrap_command::run(cx, Target::Environment(name), matches.get_flag("json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("create").no_binary_name(true)).try_get_matches_from(arguments)
    }

    #[test]
    fn arguments_require_one_name_and_accept_json() {
        args(clap::Command::new("create")).debug_assert();
        let target = parsed(&["alpha", "--json"]).expect("one environment");
        assert_eq!(
            target.get_one::<String>("name").map(String::as_str),
            Some("alpha")
        );
        assert!(target.get_flag("json"));
        for arguments in [&[][..], &["alpha", "beta"], &["alpha", "--all"]] {
            assert!(parsed(arguments).is_err(), "{arguments:?}");
        }
    }
}
