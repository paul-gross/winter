//! `ws disconnect`: remove the upstream of the matched worktrees.

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::{self, Diagnostics};
use crate::output;
use crate::ports::Ports;
use crate::registry::Registration;
use crate::targets::{self, Pattern};
use crate::termination::{CommandError, Termination};
use crate::tracking::{self, TrackingError};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Disconnect matched worktrees from their feature branch")
        .arg(
            Arg::new("patterns")
                .value_name("PATTERNS")
                .required(true)
                .num_args(1..)
                .action(ArgAction::Append)
                .help("One or more <env>/<repo> patterns"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print the result as one JSON document"),
        )
}

#[derive(Debug)]
struct Params {
    /// The patterns as typed.
    typed: Vec<String>,
    patterns: Vec<Pattern>,
    json: bool,
}

fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let typed: Vec<String> = arguments::repeated::<String>(matches, "patterns")?
        .into_iter()
        .cloned()
        .collect();
    let patterns = typed
        .iter()
        .map(|pattern| targets::parse(pattern))
        .collect::<Result<_, _>>()
        .map_err(|error| Termination::Command(Box::new(CommandError::Selection(error))))?;
    Ok(Params {
        typed,
        patterns,
        json: matches.get_flag("json"),
    })
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let params = match params(matches) {
        Ok(params) => params,
        Err(ending) => return ending,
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
    let run = match tracking::disconnect(&ports, &mut diagnostics, cx.cwd, &params.patterns) {
        Ok(run) => run,
        Err(TrackingError::Config(error)) => return Termination::Config(error),
        Err(TrackingError::EnvName(error)) => {
            return Termination::Command(Box::new(CommandError::EnvName(error)));
        }
        Err(TrackingError::Selection(error)) => {
            return Termination::Command(Box::new(CommandError::Selection(error)));
        }
        Err(TrackingError::Internal(error)) => return Termination::Internal(error),
    };
    let written = if params.json {
        let document = tracking::document(&run, &params.typed, "disconnected");
        output::document(cx.out, &document.into())
    } else {
        let header = header(run.changed.len());
        let text = tracking::text(&run, &params.typed, &header, cx.out_is_terminal);
        output::text(cx.out, &text)
    };
    if !matches!(written, Termination::Success) || run.failed.is_none() {
        return written;
    }
    if !params.json {
        for row in tracking::failure_rows(&run) {
            diagnostics::notice(diagnostics.err, &row);
        }
    }
    Termination::Reported
}

/// The line above the disconnected worktrees.
fn header(count: usize) -> String {
    format!("✓ Disconnected {count} worktree(s)")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::termination::SelectionError;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("disconnect").no_binary_name(true)).try_get_matches_from(arguments)
    }

    #[test]
    fn every_token_is_a_pattern_wherever_the_flag_stands() {
        args(clap::Command::new("disconnect")).debug_assert();

        let params =
            params(&parsed(&["alpha", "--json", "beta/api"]).expect("parsed")).expect("parameters");

        assert_eq!(params.typed, ["alpha", "beta/api"]);
        assert_eq!(params.patterns.len(), 2);
        assert!(params.json);
    }

    #[test]
    fn no_pattern_is_a_usage_error_and_a_bad_shape_a_command_error() {
        assert_eq!(
            parsed(&[]).expect_err("nothing given").kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        let refused = params(&parsed(&["alpha", "a/b/c"]).expect("parsed"));

        assert!(
            matches!(
                &refused,
                Err(Termination::Command(error))
                    if matches!(**error, CommandError::Selection(SelectionError::NotEnvRepo { .. }))
            ),
            "{refused:?}"
        );
    }
}
