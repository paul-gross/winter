//! Refresh the selected standalone repositories' pins.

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
        .about("Re-resolve configured ref pins for standalone repositories and update the lock")
        .arg(
            Arg::new("repos")
                .value_name("REPOS")
                .action(ArgAction::Append)
                .help("Standalone names or globs; all pinned standalones when omitted"),
        )
        .arg(
            Arg::new("autostash")
                .long("autostash")
                .action(ArgAction::SetTrue)
                .help("Stash a dirty working tree before re-pinning and restore it afterward"),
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
        Action::Update {
            autostash: matches.get_flag("autostash"),
        },
        matches.get_flag("json"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("update").no_binary_name(true)).try_get_matches_from(arguments)
    }

    #[test]
    fn repositories_are_optional_and_autostash_and_json_are_opt_in() {
        args(clap::Command::new("update")).debug_assert();
        let defaults = parsed(&[]).expect("update all pinned standalones");
        assert!(
            arguments::repeated::<String>(&defaults, "repos")
                .unwrap()
                .is_empty()
        );
        assert!(!defaults.get_flag("autostash") && !defaults.get_flag("json"));
        let selected =
            parsed(&["b", "--json", "lib-[ab]", "--autostash", "a*"]).expect("selection");
        let repos = arguments::repeated::<String>(&selected, "repos").unwrap();
        assert_eq!(repos, ["b", "lib-[ab]", "a*"]);
        assert!(selected.get_flag("autostash") && selected.get_flag("json"));
        assert!(parsed(&["--freeze"]).is_err());
        assert!(parsed(&["--force"]).is_err());
    }
}
