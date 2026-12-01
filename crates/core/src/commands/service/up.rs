//! `service up`: start the services the patterns select, and with `--wait` wait until they are ready.

use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::registry::Registration;
use crate::termination::Termination;
use crate::{DispatchPorts, load_workspace, service_up, services};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Start services in the matched scopes")
        .arg(
            Arg::new("patterns")
                .value_name("PATTERNS")
                .required(true)
                .num_args(1..)
                .action(ArgAction::Append)
                .help("The services to start, as <scope>/<service> patterns"),
        )
        .arg(
            Arg::new("wait")
                .long("wait")
                .action(ArgAction::SetTrue)
                .help("Wait until every selected service is observed and none is unhealthy"),
        )
        .arg(
            Arg::new("timeout")
                .long("timeout")
                .value_name("SECONDS")
                .default_value("120.0")
                .allow_hyphen_values(true)
                .value_parser(seconds)
                .help("The time each start call is given, and the time the wait is given"),
        )
}

/// A duration of `text` seconds: a number that is neither negative nor too large to hold.
fn seconds(text: &str) -> Result<Duration, String> {
    text.parse()
        .ok()
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .ok_or_else(|| "a number of seconds, neither negative nor too large".to_owned())
}

/// What the arguments ask for.
#[derive(Debug, PartialEq, Eq)]
struct Params {
    patterns: Vec<String>,
    wait: bool,
    timeout: Duration,
}

fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let patterns = arguments::repeated::<String>(matches, "patterns")?;
    let timeout = arguments::required::<Duration>(matches, "timeout")?;
    Ok(Params {
        patterns: patterns.into_iter().cloned().collect(),
        wait: matches.get_flag("wait"),
        timeout: *timeout,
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
    service_up(
        &ports,
        &mut diagnostics,
        &params.patterns,
        params.wait,
        params.timeout,
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("up").no_binary_name(true)).try_get_matches_from(arguments)
    }

    fn read(arguments: &[&str]) -> Params {
        params(&parse(arguments).expect("accepted by the parser")).expect("parameters")
    }

    #[test]
    fn the_timeout_is_two_minutes_and_there_is_no_wait_by_default() {
        args(clap::Command::new("up")).debug_assert();

        assert_eq!(
            read(&["alpha/api", "workspace"]),
            Params {
                patterns: vec!["alpha/api".to_owned(), "workspace".to_owned()],
                wait: false,
                timeout: Duration::from_secs(120),
            }
        );
    }

    #[test]
    fn a_given_timeout_is_read_in_seconds_with_the_wait_flag() {
        assert_eq!(
            read(&["alpha", "--wait", "--timeout", "1.5"]),
            Params {
                patterns: vec!["alpha".to_owned()],
                wait: true,
                timeout: Duration::from_millis(1500),
            }
        );
    }

    #[test]
    fn a_timeout_that_is_no_duration_is_refused() {
        for value in ["x", "-1", "nan", "inf", "1e300"] {
            let error = parse(&["alpha", "--timeout", value]).expect_err(value);

            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::ValueValidation,
                "{value}"
            );
        }
    }

    #[test]
    fn at_least_one_pattern_is_required() {
        let error = parse(&[]).expect_err("no pattern");

        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }
}
