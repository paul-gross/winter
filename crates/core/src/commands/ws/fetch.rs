//! `ws fetch`: refreshes each selected project once through its source checkout, and the standalones.

use clap::{Arg, ArgAction, ArgMatches};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::{self, Diagnostics};
use crate::output;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::refresh::{self, EventRow, FetchEvent, RefreshError, Scope};
use crate::registry::Registration;
use crate::targets::{self, Pattern};
use crate::termination::{CommandError, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Fetch refs from `origin` for matched project worktrees")
        .arg(
            Arg::new("patterns")
                .value_name("PATTERNS")
                .num_args(1..)
                .action(ArgAction::Append)
                .help("The worktrees to fetch for, as <env>/<repo> patterns; every one when none is given"),
        )
        .arg(
            Arg::new("standalone")
                .long("standalone")
                .action(ArgAction::SetTrue)
                .help("Fetch the standalone repositories only"),
        )
        .arg(
            Arg::new("all")
                .long("all")
                .action(ArgAction::SetTrue)
                .help("Fetch for the matched project worktrees and the standalone repositories"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print each event as one line of JSON"),
        )
}

#[derive(Debug)]
struct Params {
    patterns: Vec<Pattern>,
    scope: Scope,
    json: bool,
}

/// The parsed arguments: the combination of patterns and scope options checked, then the shape of each pattern.
fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let typed = arguments::repeated::<String>(matches, "patterns")?;
    let scope = Scope::of(
        !typed.is_empty(),
        matches.get_flag("standalone"),
        matches.get_flag("all"),
    )
    .map_err(|error| Termination::Command(Box::new(CommandError::Scope(error))))?;
    let patterns = targets::parse_all(&typed)
        .map_err(|error| Termination::Command(Box::new(CommandError::Selection(error))))?;
    Ok(Params {
        patterns,
        scope,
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
    let mut results = output::Results::new(&mut *cx.out);
    let json = params.json;
    let mut started = false;
    let mut sink = |event: &FetchEvent, diagnostics: &mut Diagnostics<'_>| {
        started |= matches!(event, FetchEvent::Started);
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
    let ended = refresh::fetch(
        &ports,
        cx.env,
        &mut diagnostics,
        cx.cwd,
        &params.patterns,
        params.scope,
        &mut sink,
    );
    let success = match ended {
        Ok(RunEnd::Completed { success }) => success,
        Ok(RunEnd::Stopped(termination)) => return termination,
        Err(RefreshError::Config(error)) => return Termination::Config(error),
        Err(RefreshError::EnvName(error)) => {
            return Termination::Command(Box::new(CommandError::EnvName(error)));
        }
        Err(RefreshError::Selection(error)) => {
            return Termination::Command(Box::new(CommandError::Selection(error)));
        }
        Err(RefreshError::Internal(error)) => return Termination::Internal(error),
    };
    if !started && !json {
        let line = nothing_to_fetch(cx.out_is_terminal);
        if let Err(termination) = results.line(&line) {
            return termination;
        }
    }
    if success {
        Termination::Success
    } else {
        Termination::Reported
    }
}

/// The line of a run that had no repository to fetch: dim on a terminal, plain otherwise.
fn nothing_to_fetch(terminal: bool) -> String {
    output::dim("Nothing to fetch", terminal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refresh::ScopeError;
    use crate::termination::SelectionError;

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("fetch").no_binary_name(true)).try_get_matches_from(arguments)
    }

    fn read(arguments: &[&str]) -> Result<Params, Termination> {
        params(&parsed(arguments).expect("accepted by the parser"))
    }

    fn refused(arguments: &[&str]) -> CommandError {
        match read(arguments) {
            Err(Termination::Command(error)) => *error,
            other => panic!("{arguments:?}: {other:?}"),
        }
    }

    #[test]
    fn no_argument_asks_for_every_project_worktree_in_text() {
        args(clap::Command::new("fetch")).debug_assert();

        let params = read(&[]).expect("parameters");

        assert!(params.patterns.is_empty());
        assert_eq!((params.scope, params.json), (Scope::Project, false));
    }

    #[test]
    fn the_patterns_come_in_order_with_the_options() {
        let params = read(&["alpha", "--json", "--all", "beta/api"]).expect("parameters");

        assert_eq!(params.patterns.len(), 2);
        assert_eq!((params.scope, params.json), (Scope::All, true));
        assert_eq!(
            read(&["--standalone"]).expect("parameters").scope,
            Scope::Standalone
        );
    }

    #[test]
    fn the_combinations_are_refused_before_the_pattern_shape() {
        assert!(matches!(
            refused(&["a/b/c", "--standalone", "--all"]),
            CommandError::Scope(ScopeError::PatternsWithStandalone)
        ));
        assert!(matches!(
            refused(&["--standalone", "--all"]),
            CommandError::Scope(ScopeError::StandaloneWithAll)
        ));
        assert!(matches!(
            refused(&["--all", "a/b/c"]),
            CommandError::Selection(SelectionError::NotEnvRepo { .. })
        ));
    }

    #[test]
    fn nothing_to_fetch_is_dim_on_a_terminal_and_plain_otherwise() {
        assert_eq!(nothing_to_fetch(false), "Nothing to fetch");
        assert_eq!(nothing_to_fetch(true), "\x1b[2mNothing to fetch\x1b[0m");
    }
}
