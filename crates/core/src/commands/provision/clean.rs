//! Run provisioning handlers' declared cleanup commands in selected feature envs.

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
use crate::context::{Context, Invoked};
use crate::provision::{Action, CHAIN, CheckMode, Request};
use crate::provision_command;
use crate::registry::Registration;
use crate::termination::{Termination, UsageError, UsageRule};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

const PATTERNS: &str = "PATTERNS";

/// What the arguments ask for.
#[derive(Debug, PartialEq, Eq)]
struct Params {
    request: Request,
    json: bool,
}

fn flag(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .action(ArgAction::SetTrue)
        .help(help)
}

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Run the configured provisioning cleanup handlers")
        .arg(
            Arg::new("patterns")
                .value_name(PATTERNS)
                .required(true)
                .action(ArgAction::Append)
                .help("Feature env names or globs"),
        )
        .arg(
            Arg::new("stage")
                .long("stage")
                .value_name("STAGE")
                .allow_hyphen_values(true)
                .value_parser(["dependency", "resource", "data"])
                .help("Run one stage in place of the chain"),
        )
        .arg(
            Arg::new("name")
                .long("name")
                .value_name("SCOPE.NAME")
                .allow_hyphen_values(true)
                .help("Run one named handler"),
        )
        .arg(flag(
            "no-service-check",
            "Do not check the services a stage requires",
        ))
        .arg(flag(
            "confirm-clean",
            "Confirm that cleanup handlers may run; required unless --dry-run",
        ))
        .arg(flag("dry-run", "Report what would run, and run nothing"))
        .arg(flag("json", "Print each event as one line of JSON"))
}

fn params(matches: &ArgMatches, invoked: &Invoked) -> Result<Params, Termination> {
    let dry_run = matches.get_flag("dry-run");
    if !dry_run && !matches.get_flag("confirm-clean") {
        return Err(Termination::Usage(Box::new(UsageError::Rule {
            command_path: invoked.path.clone(),
            usage: invoked.usage.clone(),
            rule: UsageRule::UnconfirmedCleanup,
        })));
    }
    let patterns = arguments::repeated::<String>(matches, "patterns")?
        .into_iter()
        .cloned()
        .collect();
    let stage = matches
        .get_one::<String>("stage")
        .and_then(|given| CHAIN.into_iter().find(|stage| stage.to_string() == *given));
    let service_check = if matches.get_flag("no-service-check") {
        CheckMode::Bypass
    } else {
        CheckMode::Run
    };
    Ok(Params {
        request: Request {
            patterns,
            stage,
            action: Action::Clean,
            seed: false,
            name: matches.get_one::<String>("name").cloned(),
            service_check,
            dry_run,
        },
        json: matches.get_flag("json"),
    })
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let Params { request, json } = match params(matches, cx.invoked) {
        Ok(params) => params,
        Err(ended) => return ended,
    };
    provision_command::run(cx, &request, json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provision::Stage;
    use crate::termination::Usage;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("clean").no_binary_name(true)).try_get_matches_from(arguments)
    }

    fn read(arguments: &[&str]) -> Result<Params, Termination> {
        let invoked = Invoked {
            path: vec!["provision".to_owned(), "clean".to_owned()],
            usage: Usage {
                line: "Usage: winter-workspace provision clean [OPTIONS] <PATTERNS>...".to_owned(),
                help_command: "winter-workspace provision clean --help".to_owned(),
            },
        };
        params(
            &parsed(arguments).expect("accepted by the parser"),
            &invoked,
        )
    }

    #[test]
    fn confirmed_cleanup_runs_the_chain_with_the_service_check() {
        args(clap::Command::new("clean")).debug_assert();

        assert_eq!(
            read(&["beta", "a*", "--confirm-clean"]).expect("confirmed"),
            Params {
                request: Request {
                    patterns: ["beta", "a*"].map(str::to_owned).to_vec(),
                    stage: None,
                    action: Action::Clean,
                    seed: false,
                    name: None,
                    service_check: CheckMode::Run,
                    dry_run: false,
                },
                json: false,
            }
        );
    }

    #[test]
    fn cleanup_requires_confirmation_unless_it_is_a_dry_run() {
        let ending = read(&["alpha"]).expect_err("confirmation is required");
        assert!(matches!(
            ending,
            Termination::Usage(error) if matches!(
                *error,
                UsageError::Rule { rule: UsageRule::UnconfirmedCleanup, .. }
            )
        ));
        for arguments in [
            &["alpha", "--dry-run"][..],
            &["alpha", "--dry-run", "--confirm-clean"],
        ] {
            assert!(read(arguments).expect("preview").request.dry_run);
        }
    }

    #[test]
    fn each_option_reaches_the_request() {
        assert_eq!(
            read(&[
                "alpha",
                "--stage",
                "resource",
                "--name",
                "feature.db",
                "--no-service-check",
                "--dry-run",
                "--json",
            ])
            .expect("preview"),
            Params {
                request: Request {
                    patterns: vec!["alpha".to_owned()],
                    stage: Some(Stage::Resource),
                    action: Action::Clean,
                    seed: false,
                    name: Some("feature.db".to_owned()),
                    service_check: CheckMode::Bypass,
                    dry_run: true,
                },
                json: true,
            }
        );
    }

    #[test]
    fn no_option_that_changes_the_action_is_accepted() {
        for option in ["--destroy", "--reset", "--seed"] {
            assert_eq!(
                parsed(&["alpha", "--confirm-clean", option])
                    .expect_err("unsupported option")
                    .kind(),
                clap::error::ErrorKind::UnknownArgument,
                "{option}"
            );
        }
    }
}
