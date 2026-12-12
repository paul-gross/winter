//! `dashboard`: the terminal dashboard of the workspace.

use clap::ArgMatches;

use crate::context::Context;
use crate::dashboard;
use crate::registry::Registration;
use crate::termination::Termination;

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command.about("Launch the terminal dashboard")
}

fn run(_: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    dashboard::run(cx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("dashboard").no_binary_name(true)).try_get_matches_from(arguments)
    }

    #[test]
    fn the_command_is_visible_and_takes_no_argument_or_option() {
        let command = args(clap::Command::new("dashboard"));

        assert!(matches!(
            REGISTRATION,
            Registration::Command { hidden: false, .. }
        ));
        assert_eq!(command.get_arguments().count(), 0);
        assert!(parsed(&[]).is_ok());
        assert!(parsed(&["api"]).is_err());
        assert!(parsed(&["--json"]).is_err());
    }
}
