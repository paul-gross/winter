//! `service catalog`: the names of the services the active providers declare.

use clap::ArgMatches;

use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::registry::Registration;
use crate::termination::Termination;
use crate::{DispatchPorts, load_workspace, service_catalog, services};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: true,
};

fn args(command: clap::Command) -> clap::Command {
    command.about("List the declared services as JSON")
}

fn run(_: &ArgMatches, cx: &mut Context<'_>) -> Termination {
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
    service_catalog(&ports, &mut diagnostics, &mut *cx.out).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_takes_no_argument() {
        args(clap::Command::new("catalog")).debug_assert();

        let command = args(clap::Command::new("catalog").no_binary_name(true));
        assert!(command.clone().try_get_matches_from([""; 0]).is_ok());
        assert!(command.clone().try_get_matches_from(["--json"]).is_err());
        assert!(command.try_get_matches_from(["alpha/api"]).is_err());
    }
}
