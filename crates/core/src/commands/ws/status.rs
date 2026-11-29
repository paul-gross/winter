//! `ws status`: shows the git state of every worktree, source checkout, and standalone.

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::{self, Diagnostics};
use crate::output;
use crate::ports::Ports;
use crate::refresh::{self, EventRow, FetchEvent};
use crate::registry::Registration;
use crate::status::{self, StatusEnd, StatusError};
use crate::targets::{self, Pattern};
use crate::termination::{CommandError, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Show the git state of every worktree, source checkout, and standalone")
        .arg(
            Arg::new("patterns")
                .value_name("PATTERNS")
                .num_args(1..)
                .action(ArgAction::Append)
                .help(
                    "The worktrees to show, as <env>/<repo> patterns; every one when none is given",
                ),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print one JSON document, after the events of a --fetch"),
        )
        .arg(
            Arg::new("fetch")
                .long("fetch")
                .action(ArgAction::SetTrue)
                .help("Fetch for the matched project worktrees first"),
        )
}

#[derive(Debug)]
struct Params {
    patterns: Vec<Pattern>,
    json: bool,
    fetch: bool,
}

/// The parsed arguments, with the shape of each pattern checked.
fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let typed = arguments::repeated::<String>(matches, "patterns")?;
    let patterns = targets::parse_all(&typed)
        .map_err(|error| Termination::Command(Box::new(CommandError::Selection(error))))?;
    Ok(Params {
        patterns,
        json: matches.get_flag("json"),
        fetch: matches.get_flag("fetch"),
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
    let json = params.json;
    let mut results = output::Results::new(&mut *cx.out);
    let mut sink = |event: &FetchEvent, diagnostics: &mut Diagnostics<'_>| {
        if json {
            for document in refresh::event_documents(event) {
                results.event(&document)?;
            }
            return Ok(());
        }
        match refresh::event_row(event) {
            Some(EventRow::Out(line)) => results.line(&line),
            Some(EventRow::Err(line)) => {
                diagnostics::notice(diagnostics.err, &line);
                Ok(())
            }
            None => Ok(()),
        }
    };
    let ended = status::run(
        &ports,
        cx.env,
        &mut diagnostics,
        cx.cwd,
        &params.patterns,
        params.fetch,
        &mut sink,
    );
    let (document, text, code) = match ended {
        Ok(StatusEnd::Collected {
            document,
            text,
            code,
        }) => (document, text, code),
        Ok(StatusEnd::Stopped(termination)) => return termination,
        Err(StatusError::Config(error)) => return Termination::Config(error),
        Err(StatusError::Collection(error)) => return Termination::StatusCollection(error),
    };
    let written = if json {
        output::document(cx.out, &document)
    } else {
        output::text(cx.out, &text)
    };
    match written {
        Termination::Success if code != 0 => Termination::Reported,
        written => written,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::termination::SelectionError;

    fn read(arguments: &[&str]) -> Result<Params, Termination> {
        let matches = args(clap::Command::new("node").no_binary_name(true))
            .try_get_matches_from(arguments)
            .expect("accepted by the parser");
        params(&matches)
    }

    #[test]
    fn no_argument_asks_for_every_worktree_in_text_without_a_fetch() {
        args(clap::Command::new("node")).debug_assert();

        let params = read(&[]).expect("parameters");

        assert!(params.patterns.is_empty());
        assert_eq!((params.json, params.fetch), (false, false));
    }

    #[test]
    fn the_patterns_come_in_order_with_the_options() {
        let params = read(&["alpha", "--json", "beta/api", "--fetch"]).expect("parameters");

        let typed: Vec<String> = params
            .patterns
            .iter()
            .map(|pattern| format!("{}/{}", pattern.env, pattern.repo))
            .collect();
        assert_eq!(typed, ["alpha/*", "beta/api"]);
        assert_eq!((params.json, params.fetch), (true, true));
    }

    #[test]
    fn a_pattern_of_the_wrong_shape_is_refused() {
        let refused = read(&["a/b/c"]);

        assert!(
            matches!(
                &refused,
                Err(Termination::Command(error)) if matches!(
                    **error,
                    CommandError::Selection(SelectionError::NotEnvRepo { .. })
                )
            ),
            "{refused:?}"
        );
    }
}
