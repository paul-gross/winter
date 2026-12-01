//! `clean`: run the declared `clean` command of each handler of the feature envs the patterns select.

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::{self, Diagnostics};
use crate::output;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::provision::events::{self, ProvisionEvent, TextStream};
use crate::provision::{
    self, Action, CHAIN, CheckMode, PREVIEW_DISCLAIMER, ProvisionError, Provisioned, Request,
};
use crate::registry::Registration;
use crate::termination::{CommandError, Termination};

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
        .about("Run the declared clean commands of the feature envs the patterns select")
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
        .arg(flag("dry-run", "Report what would run, and run nothing"))
        .arg(flag("json", "Print each event as one line of JSON"))
}

fn params(matches: &ArgMatches) -> Result<Params, Termination> {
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
    let ports = Ports {
        files: cx.files,
        writer: cx.file_writer,
        programs: cx.programs,
        tracer: cx.tracer,
    };
    let mut diagnostics = Diagnostics {
        err: &mut *cx.err,
        log: cx.log,
    };
    let out = &mut *cx.out;
    let mut sink = |event: &ProvisionEvent, diagnostics: &mut Diagnostics<'_>| {
        let mut results = output::Results::new(&mut *out);
        if json {
            return results.event(&events::json(event));
        }
        match events::text(event, request.action) {
            Some((TextStream::Stdout, line)) => results.line(&line)?,
            Some((TextStream::Stderr, line)) => diagnostics::notice(diagnostics.err, &line),
            None => {}
        }
        Ok(())
    };
    let provisioned = provision::run(
        &ports,
        cx.host,
        cx.interrupts,
        cx.env,
        &mut diagnostics,
        cx.cwd,
        &request,
        &mut sink,
    );
    match provisioned {
        Ok(Provisioned::NoMatch { line }) => output::line(cx.out, &line),
        Ok(Provisioned::Ran(RunEnd::Completed { success })) => {
            let written = if request.dry_run && !json {
                output::line(cx.out, PREVIEW_DISCLAIMER)
            } else {
                Termination::Success
            };
            match written {
                Termination::Success if !success => Termination::Reported,
                written => written,
            }
        }
        Ok(Provisioned::Ran(RunEnd::Stopped(ending))) => ending,
        Ok(Provisioned::Interrupted(_)) => Termination::Aborted { interrupted: true },
        Err(ProvisionError::Config(error)) => Termination::Config(error),
        Err(ProvisionError::Command(error)) => {
            Termination::Command(Box::new(CommandError::Provision(error)))
        }
        Err(ProvisionError::EnvName(error)) => {
            Termination::Command(Box::new(CommandError::EnvName(error)))
        }
        Err(ProvisionError::Selection(error)) => {
            Termination::Command(Box::new(CommandError::Selection(error)))
        }
        Err(ProvisionError::Internal(error)) => Termination::Internal(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provision::Stage;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("clean").no_binary_name(true)).try_get_matches_from(arguments)
    }

    fn read(arguments: &[&str]) -> Params {
        params(&parsed(arguments).expect("accepted by the parser")).expect("parameters")
    }

    #[test]
    fn patterns_alone_clean_the_chain_with_the_service_check() {
        args(clap::Command::new("clean")).debug_assert();

        assert_eq!(
            read(&["beta", "a*"]),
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
            ]),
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
                parsed(&["alpha", option])
                    .expect_err("unsupported option")
                    .kind(),
                clap::error::ErrorKind::UnknownArgument,
                "{option}"
            );
        }
    }
}
