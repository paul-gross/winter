//! `service logs`: the logs of the services the patterns match, as a backlog or followed.

use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::registry::Registration;
use crate::termination::Termination;
use crate::{
    DispatchError, DispatchPorts, LogBound, LogRequest, LogsEnd, Tail, load_workspace,
    service_logs, services,
};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Print the logs of matched services")
        .arg(
            Arg::new("patterns")
                .value_name("PATTERNS")
                .required(true)
                .num_args(1..)
                .action(ArgAction::Append)
                .help("The services whose logs to print, as <scope>/<service> patterns"),
        )
        .arg(
            Arg::new("tail")
                .short('n')
                .long("tail")
                .value_name("N")
                .default_value("200")
                .allow_hyphen_values(true)
                .value_parser(tail)
                .help("How many of the last lines to print, a positive integer or all"),
        )
        .arg(bound_arg(
            "since",
            "Leave out records before this: a duration ago, as 5m, or an RFC 3339 timestamp",
        ))
        .arg(bound_arg(
            "until",
            "Leave out records after this: a duration ago, as 5m, or an RFC 3339 timestamp",
        ))
        .arg(
            Arg::new("timestamps")
                .short('t')
                .long("timestamps")
                .action(ArgAction::SetTrue)
                .help("Open each line with the time of its record"),
        )
        .arg(
            Arg::new("follow")
                .short('f')
                .long("follow")
                .action(ArgAction::SetTrue)
                .help("Print each line as it arrives, until every provider ends"),
        )
}

/// The option of one end of the time range; the empty default is no bound.
fn bound_arg(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .value_name("DUR|TS")
        .default_value("")
        .hide_default_value(true)
        .allow_hyphen_values(true)
        .value_parser(bound)
        .help(help)
}

/// `value` as a tail: `all`, or a positive integer.
fn tail(value: &str) -> Result<Tail, String> {
    if value == "all" {
        return Ok(Tail::All);
    }
    match value.parse::<u32>() {
        Ok(lines) if lines > 0 => Ok(Tail::Last(lines)),
        _ => Err("a positive integer or all".to_owned()),
    }
}

/// `value` as a bound: none when empty, a duration `<N>(s|m|h|d)`, or an RFC 3339 timestamp.
fn bound(value: &str) -> Result<Option<LogBound>, String> {
    if value.is_empty() {
        return Ok(None);
    }
    duration(value)
        .map(LogBound::Ago)
        .or_else(|| {
            OffsetDateTime::parse(value, &Rfc3339)
                .ok()
                .map(LogBound::At)
        })
        .map(Some)
        .ok_or_else(|| "a duration <N>(s|m|h|d) or an RFC 3339 timestamp".to_owned())
}

/// `value` as a duration `<N>(s|m|h|d)`; `None` when it is not one, or too large to hold.
fn duration(value: &str) -> Option<Duration> {
    let (count, unit) = value.split_at_checked(value.len().checked_sub(1)?)?;
    let seconds = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => return None,
    };
    if count.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let count: u64 = count.parse().ok()?;
    count.checked_mul(seconds).map(Duration::from_secs)
}

/// What the arguments ask for.
#[derive(Debug, PartialEq, Eq)]
struct Params {
    patterns: Vec<String>,
    request: LogRequest,
}

fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let patterns = arguments::repeated::<String>(matches, "patterns")?;
    Ok(Params {
        patterns: patterns.into_iter().cloned().collect(),
        request: LogRequest {
            tail: *arguments::required::<Tail>(matches, "tail")?,
            since: *arguments::required::<Option<LogBound>>(matches, "since")?,
            until: *arguments::required::<Option<LogBound>>(matches, "until")?,
            timestamps: matches.get_flag("timestamps"),
            follow: matches.get_flag("follow"),
        },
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
    ending(service_logs(
        &ports,
        &mut diagnostics,
        &params.patterns,
        &params.request,
        &mut *cx.out,
    ))
}

/// How the invocation ends on what the domain entry answered; the entry has written all there is to say.
fn ending(answer: Result<LogsEnd, DispatchError>) -> Termination {
    match answer {
        Err(_) | Ok(LogsEnd::NoProvider | LogsEnd::Unrouted { .. }) => Termination::Reported,
        Ok(LogsEnd::Ran {
            interrupted: true, ..
        }) => Termination::Interrupted,
        Ok(LogsEnd::Ran { closed: true, .. }) => Termination::BrokenPipe,
        Ok(LogsEnd::Ran { failures, .. }) => failures
            .first()
            .map_or(Termination::Success, |(_, failure)| {
                Termination::Provider(failure.exit.max(1))
            }),
    }
}

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind;

    use super::*;
    use crate::{Backend, ProviderFailure};

    fn read(arguments: &[&str]) -> Result<Params, ErrorKind> {
        args(clap::Command::new("logs").no_binary_name(true))
            .try_get_matches_from(arguments)
            .map(|matches| params(&matches).expect("parameters"))
            .map_err(|error| error.kind())
    }

    fn request(arguments: &[&str]) -> LogRequest {
        read(&[&["alpha/api"], arguments].concat())
            .expect("accepted")
            .request
    }

    #[test]
    fn the_patterns_are_required_and_the_defaults_are_200_lines_unbounded_untimed_and_not_followed()
    {
        args(clap::Command::new("logs")).debug_assert();

        assert_eq!(read(&[]), Err(ErrorKind::MissingRequiredArgument));
        assert_eq!(
            read(&["alpha/api", "b*"]),
            Ok(Params {
                patterns: vec!["alpha/api".to_owned(), "b*".to_owned()],
                request: LogRequest {
                    tail: Tail::Last(200),
                    since: None,
                    until: None,
                    timestamps: false,
                    follow: false,
                },
            })
        );
        assert!(request(&["-f"]).follow);
        assert!(request(&["--follow"]).follow);
    }

    #[test]
    fn the_tail_is_a_positive_integer_or_all() {
        assert_eq!(request(&["-n", "3"]).tail, Tail::Last(3));
        assert_eq!(request(&["--tail", "all"]).tail, Tail::All);
        for value in ["0", "x", "-1", "", "4294967296"] {
            assert_eq!(
                read(&["alpha/api", "--tail", value]),
                Err(ErrorKind::ValueValidation),
                "{value}"
            );
        }
        assert!(request(&["-t"]).timestamps);
        assert!(request(&["--timestamps"]).timestamps);
    }

    #[test]
    fn a_bound_is_a_duration_ago_or_a_timestamp() {
        let ago = |seconds| Some(LogBound::Ago(Duration::from_secs(seconds)));
        let instant = OffsetDateTime::parse("2026-01-01T00:00:00Z", &Rfc3339).expect("a time");

        assert_eq!(request(&["--since", "90s"]).since, ago(90));
        assert_eq!(request(&["--since", "5m"]).since, ago(300));
        assert_eq!(request(&["--until", "2h"]).until, ago(7200));
        assert_eq!(request(&["--until", "1d"]).until, ago(86400));
        assert_eq!(
            request(&["--since", "2026-01-01T00:00:00Z"]).since,
            Some(LogBound::At(instant))
        );
        assert_eq!(request(&["--since", ""]).since, None);
    }

    #[test]
    fn any_other_bound_is_refused_one_too_large_to_hold_among_them() {
        let too_large = format!("{}d", u64::MAX);
        let values = [
            "yesterday",
            "5",
            "m",
            "+5m",
            "-5m",
            "5w",
            "1.5h",
            "2026-01-01",
            "5é",
            &too_large,
        ];

        for option in ["--since", "--until"] {
            for value in values {
                assert_eq!(
                    read(&["alpha/api", option, value]),
                    Err(ErrorKind::ValueValidation),
                    "{option} {value}"
                );
            }
        }
    }

    fn ran(exits: &[u8], interrupted: bool, closed: bool) -> Termination {
        let failures = exits
            .iter()
            .map(|&exit| {
                let failure = ProviderFailure {
                    exit,
                    message: "it failed".to_owned(),
                };
                (Backend::Tmux, failure)
            })
            .collect();
        ending(Ok(LogsEnd::Ran {
            failures,
            unmatched: vec!["alpha/nope".to_owned()],
            interrupted,
            closed,
        }))
    }

    #[test]
    fn a_refusal_in_any_form_is_already_reported() {
        let unrouted = LogsEnd::Unrouted {
            unmatched: vec!["alpha/api".to_owned()],
        };
        let collision = DispatchError::Collision {
            service: "api".to_owned(),
            first: Backend::Docker,
            second: Backend::Tmux,
        };

        for answer in [Ok(LogsEnd::NoProvider), Ok(unrouted), Err(collision)] {
            assert_eq!(ending(answer).exit_code(), 1);
        }
    }

    #[test]
    fn the_calls_end_with_the_first_failures_code_which_is_never_0() {
        assert!(matches!(ran(&[], false, false), Termination::Success));
        assert!(matches!(
            ran(&[7, 2], false, false),
            Termination::Provider(7)
        ));
        assert!(matches!(ran(&[0], false, false), Termination::Provider(1)));
    }

    #[test]
    fn an_interrupt_is_130_whatever_else_happened() {
        let ending = ran(&[7], true, true);

        assert!(matches!(ending, Termination::Interrupted));
        assert_eq!(ending.exit_code(), 130);
    }

    #[test]
    fn a_closed_stdout_is_a_broken_pipe_before_any_failure() {
        assert!(matches!(ran(&[7], false, true), Termination::BrokenPipe));
    }
}
