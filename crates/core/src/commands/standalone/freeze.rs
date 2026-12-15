//! Pin selected standalone repositories to their current commits.

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
use crate::context::Context;
use crate::registry::Registration;
use crate::standalone_command::{self, Action};
use crate::termination::Termination;

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Pin unpinned standalone repositories to their current commits")
        .long_about("Pin unpinned standalone repositories to their current commits. Write each ref to the file declaring the repository and update the lock without fetching or changing the checkout.")
        .arg(
            Arg::new("repos")
                .value_name("REPOS")
                .action(ArgAction::Append)
                .help("Standalone names or globs; all standalones when omitted"),
        )
        .arg(
            Arg::new("force")
                .long("force")
                .action(ArgAction::SetTrue)
                .help("Pin a checkout even when it has uncommitted changes"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print each event as one line of JSON"),
        )
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let repos = match arguments::repeated::<String>(matches, "repos") {
        Ok(repos) => repos,
        Err(ending) => return ending,
    };
    standalone_command::run(
        cx,
        &repos,
        Action::Freeze {
            force: matches.get_flag("force"),
        },
        matches.get_flag("json"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("freeze").no_binary_name(true)).try_get_matches_from(arguments)
    }

    #[test]
    fn repositories_are_optional_and_force_and_json_are_opt_in() {
        args(clap::Command::new("freeze")).debug_assert();
        let defaults = parsed(&[]).expect("freeze all standalones");
        assert!(
            arguments::repeated::<String>(&defaults, "repos")
                .unwrap()
                .is_empty()
        );
        assert!(!defaults.get_flag("force") && !defaults.get_flag("json"));
        let selected = parsed(&["--force", "lib", "--json"]).expect("selection");
        let repos = arguments::repeated::<String>(&selected, "repos").unwrap();
        assert_eq!(repos, ["lib"]);
        assert!(selected.get_flag("force") && selected.get_flag("json"));
        assert!(parsed(&["--freeze"]).is_err());
        assert!(parsed(&["--autostash"]).is_err());
    }
}
