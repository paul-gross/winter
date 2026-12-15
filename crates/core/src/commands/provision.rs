//! `provision`: install the dependencies, create the resources, and load the data of the feature envs the
//! patterns select.

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
use crate::context::Context;
use crate::provision::{Action, CHAIN, CheckMode, Request, Stage};
use crate::provision_command;
use crate::registry::Registration;
use crate::termination::{CommandError, ProvisionCommandError, Termination};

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
    let path = arguments::invocation(&command);
    command
        .about("Install dependencies, create resources and load data")
        .after_help(format!(
            "Use '{path} -- clean' to provision an environment named 'clean'."
        ))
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
        .arg(flag("destroy", "Run each handler's destroy command"))
        .arg(flag(
            "reset",
            "Run each handler's reset command, or destroy and then apply",
        ))
        .arg(flag(
            "seed",
            "Run the resource stage and then the data stage",
        ))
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
        .arg(flag("dry-run", "Report what would run, and run nothing"))
        .arg(flag("json", "Print each event as one line of JSON"))
}

/// The request the arguments make, or the first refusal of a combination of them.
fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let patterns = arguments::repeated::<String>(matches, "patterns")?
        .into_iter()
        .cloned()
        .collect();
    let stage = matches
        .get_one::<String>("stage")
        .and_then(|given| CHAIN.into_iter().find(|stage| stage.to_string() == *given));
    let name = matches.get_one::<String>("name").cloned();
    let destroy = matches.get_flag("destroy");
    let reset = matches.get_flag("reset");
    let seed = matches.get_flag("seed");

    let action_flag = if reset {
        Some("--reset")
    } else if destroy {
        Some("--destroy")
    } else {
        None
    };
    let refusal = if reset && destroy {
        Some(ProvisionCommandError::ResetWithDestroy)
    } else if seed && stage != Some(Stage::Resource) {
        Some(ProvisionCommandError::SeedWithoutResourceStage)
    } else if seed && let Some(flag) = action_flag {
        Some(ProvisionCommandError::SeedWithAction { flag })
    } else if seed && name.is_some() {
        Some(ProvisionCommandError::SeedWithName)
    } else if let Some(flag) = action_flag
        && stage.is_none()
        && name.is_none()
    {
        Some(ProvisionCommandError::ActionWithoutTarget { flag })
    } else {
        None
    };
    if let Some(refusal) = refusal {
        return Err(Termination::Command(Box::new(CommandError::Provision(
            refusal,
        ))));
    }

    let action = if destroy {
        Action::Destroy
    } else if reset {
        Action::Reset
    } else {
        Action::Apply
    };
    let service_check = if matches.get_flag("no-service-check") {
        CheckMode::Bypass
    } else {
        CheckMode::Run
    };
    Ok(Params {
        request: Request {
            patterns,
            stage,
            action,
            seed,
            name,
            service_check,
            dry_run: matches.get_flag("dry-run"),
        },
        json: matches.get_flag("json"),
    })
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let Params { request, json } = match params(matches) {
        Ok(params) => params,
        Err(ended) => return ended,
    };
    provision_command::run(cx, &request, json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("provision").no_binary_name(true)).try_get_matches_from(arguments)
    }

    fn read(arguments: &[&str]) -> Result<Params, Termination> {
        params(&parsed(arguments).expect("accepted by the parser"))
    }

    fn refused(arguments: &[&str]) -> ProvisionCommandError {
        match read(arguments) {
            Err(Termination::Command(error)) => match *error {
                CommandError::Provision(refusal) => refusal,
                other => panic!("{arguments:?}: {other:?}"),
            },
            other => panic!("{arguments:?}: {other:?}"),
        }
    }

    fn request(arguments: &[&str]) -> Request {
        read(arguments).expect("parameters").request
    }

    #[test]
    fn patterns_alone_apply_the_chain_with_the_service_check() {
        args(clap::Command::new("provision")).debug_assert();

        assert_eq!(
            read(&["beta", "a*", "beta"]).expect("parameters"),
            Params {
                request: Request {
                    patterns: ["beta", "a*", "beta"].map(str::to_owned).to_vec(),
                    stage: None,
                    action: Action::Apply,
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
    fn each_option_reaches_the_request() {
        let given = read(&[
            "alpha",
            "--stage",
            "data",
            "--destroy",
            "--name",
            "-x.y",
            "--no-service-check",
            "--dry-run",
            "--json",
        ])
        .expect("parameters");
        assert_eq!(
            given,
            Params {
                request: Request {
                    patterns: vec!["alpha".to_owned()],
                    stage: Some(Stage::Data),
                    action: Action::Destroy,
                    seed: false,
                    name: Some("-x.y".to_owned()),
                    service_check: CheckMode::Bypass,
                    dry_run: true,
                },
                json: true,
            }
        );
        assert_eq!(
            request(&["alpha", "--reset", "--name", "feature.db"]).action,
            Action::Reset
        );
        let seeded = request(&["alpha", "--seed", "--stage", "resource"]);
        assert_eq!(
            (seeded.seed, seeded.stage, seeded.action),
            (true, Some(Stage::Resource), Action::Apply)
        );
        assert_eq!(
            request(&["alpha", "--stage", "dependency"]).stage,
            Some(Stage::Dependency)
        );
    }

    #[test]
    fn each_combination_is_refused_and_the_first_rule_wins() {
        use ProvisionCommandError as Refusal;
        assert_eq!(
            refused(&["a/b", "--reset", "--destroy", "--seed", "--name", "x"]),
            Refusal::ResetWithDestroy
        );
        assert_eq!(
            refused(&["alpha", "--seed", "--reset", "--name", "x"]),
            Refusal::SeedWithoutResourceStage
        );
        assert_eq!(
            refused(&["alpha", "--seed", "--stage", "data"]),
            Refusal::SeedWithoutResourceStage
        );
        for flag in ["--reset", "--destroy"] {
            assert_eq!(
                refused(&[
                    "alpha", "--seed", "--stage", "resource", flag, "--name", "x"
                ]),
                Refusal::SeedWithAction { flag }
            );
            assert_eq!(
                refused(&["a/b", flag]),
                Refusal::ActionWithoutTarget { flag }
            );
        }
        assert_eq!(
            refused(&["alpha", "--seed", "--stage", "resource", "--name", "x"]),
            Refusal::SeedWithName
        );
    }

    #[test]
    fn the_parser_wants_a_pattern_a_known_stage_and_each_option_once() {
        use clap::error::ErrorKind;
        for (arguments, kind) in [
            (&[][..], ErrorKind::MissingRequiredArgument),
            (&["alpha", "--stage", "other"], ErrorKind::InvalidValue),
            (&["alpha", "--stage", "-x"], ErrorKind::InvalidValue),
            (&["alpha", "--json", "--json"], ErrorKind::ArgumentConflict),
            (&["alpha", "--force"], ErrorKind::UnknownArgument),
        ] {
            assert_eq!(
                parsed(arguments).expect_err("a usage error").kind(),
                kind,
                "{arguments:?}"
            );
        }
    }
}
