//! `ws connect`: make the matched worktrees follow a feature branch of `origin`.

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::{self, Diagnostics};
use crate::output;
use crate::ports::Ports;
use crate::registry::Registration;
use crate::targets::{self, Pattern};
use crate::termination::{CommandError, Termination};
use crate::tracking::{self, TrackingError, TrackingRun};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Connect matched worktrees to a remote feature branch")
        .arg(
            Arg::new("tokens")
                .value_name("PATTERNS... FEATURE_BRANCH")
                .required(true)
                .num_args(1..)
                .action(ArgAction::Append)
                .help("One or more <env>/<repo> patterns, then the feature branch"),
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
    feature_branch: String,
    json: bool,
}

/// The parsed arguments: the branch split off the last token, then the shape of each pattern checked.
fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let tokens = arguments::repeated::<String>(matches, "tokens")?;
    let (typed, feature_branch) = arguments::split_last(&tokens, "FEATURE_BRANCH")
        .map_err(|error| Termination::Command(Box::new(CommandError::Split(error))))?;
    let patterns = typed
        .iter()
        .map(|pattern| targets::parse(pattern))
        .collect::<Result<_, _>>()
        .map_err(|error| Termination::Command(Box::new(CommandError::Selection(error))))?;
    Ok(Params {
        typed: typed.iter().map(|&pattern| pattern.clone()).collect(),
        patterns,
        feature_branch: feature_branch.to_owned(),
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
    let connected = tracking::connect(
        &ports,
        &mut diagnostics,
        cx.cwd,
        &params.patterns,
        &params.feature_branch,
    );
    let run = match connected {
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
        output::document(cx.out, &document(&params, &run))
    } else {
        let header = header(run.changed.len(), &params.feature_branch);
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

/// The line above the connected worktrees.
fn header(count: usize, feature_branch: &str) -> String {
    format!("✓ Connected {count} worktree(s) → {feature_branch}")
}

fn document(params: &Params, run: &TrackingRun) -> serde_json::Value {
    let mut document = tracking::document(run, &params.typed, "connected");
    document.insert(
        "feature_branch".to_owned(),
        serde_json::Value::from(params.feature_branch.as_str()),
    );
    document.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arguments::SplitError;
    use crate::termination::SelectionError;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("connect").no_binary_name(true)).try_get_matches_from(arguments)
    }

    fn refused(arguments: &[&str]) -> CommandError {
        match params(&parsed(arguments).expect("accepted by the parser")) {
            Err(Termination::Command(error)) => *error,
            other => panic!("{arguments:?}: {other:?}"),
        }
    }

    #[test]
    fn the_last_token_is_the_branch_wherever_the_flag_stands() {
        args(clap::Command::new("connect")).debug_assert();

        let params = params(&parsed(&["alpha", "--json", "beta/api", "feat/x"]).expect("parsed"))
            .expect("parameters");

        assert_eq!(params.typed, ["alpha", "beta/api"]);
        assert_eq!(params.patterns.len(), 2);
        assert_eq!(params.feature_branch, "feat/x");
        assert!(params.json);
    }

    #[test]
    fn no_token_is_a_usage_error_of_the_parser() {
        assert_eq!(
            parsed(&[]).expect_err("nothing given").kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn one_token_then_an_empty_branch_then_a_pattern_shape_is_refused() {
        // Each command line also breaks every later rule it can.
        assert!(matches!(
            refused(&["a/b/c"]),
            CommandError::Split(SplitError::TooFew { .. })
        ));
        assert!(matches!(
            refused(&[""]),
            CommandError::Split(SplitError::TooFew { .. })
        ));
        assert!(matches!(
            refused(&["a/b/c", ""]),
            CommandError::Split(SplitError::EmptyLast { .. })
        ));
        assert!(matches!(
            refused(&["alpha", "a/b/c", "feat/x"]),
            CommandError::Selection(SelectionError::NotEnvRepo { .. })
        ));
        assert!(matches!(
            refused(&["", "feat/x"]),
            CommandError::Selection(SelectionError::EmptyPattern)
        ));
    }
}
