//! `ws fetch`: refreshes each selected project once through its source checkout, and the standalones.

use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{Value, json};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::{self, Diagnostics};
use crate::output;
use crate::pins::outcome::rendered;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::refresh::{self, FetchEvent, Label, RefreshError, Scope, SourceSync};
use crate::registry::Registration;
use crate::targets::{self, Pattern};
use crate::termination::{CommandError, RepoError, Termination};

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
            for document in documents(event) {
                results.event(&document)?;
            }
            return Ok(());
        }
        match row(event) {
            Some(Row::Out(line)) => results.line(&line),
            Some(Row::Err(line)) => {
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

/// The `--json` lines of one event.
fn documents(event: &FetchEvent) -> Vec<Value> {
    match event {
        FetchEvent::TargetsMissing {
            worktrees,
            standalones,
        } => targets::target_missing_events(worktrees, standalones),
        FetchEvent::Started => vec![json!({"type": "fetch_started"})],
        FetchEvent::Fetched {
            scope,
            repo,
            result,
        } => {
            let synced = result.as_ref().ok();
            vec![json!({
                "type": "repo_fetched",
                "scope": scope.name(),
                "repo": repo,
                "success": result.is_ok(),
                "commits": synced.map_or(0, |synced| synced.commits),
                "error": result.as_ref().err().map(|error| rendered(error)),
                "warning": synced.and_then(|synced| synced.warning.as_deref()),
            })]
        }
        FetchEvent::Completed { success } => {
            vec![json!({"type": "fetch_completed", "success": success})]
        }
    }
}

/// One human line of an event, and the stream it belongs on. Neither holds its last newline.
#[derive(Debug, PartialEq, Eq)]
enum Row {
    Out(String),
    Err(String),
}

/// The human line of one event; the missing targets have none, since each was already warned. The line of a
/// completion starts with a newline, which gives the blank line before it.
fn row(event: &FetchEvent) -> Option<Row> {
    Some(match event {
        FetchEvent::TargetsMissing { .. } => return None,
        FetchEvent::Started => Row::Out("→ fetching".to_owned()),
        FetchEvent::Fetched {
            scope,
            repo,
            result,
        } => fetched_row(*scope, repo, result),
        FetchEvent::Completed { success: true } => Row::Out("\n✓ fetch complete".to_owned()),
        FetchEvent::Completed { success: false } => Row::Err("\n✗ fetch had errors".to_owned()),
    })
}

/// The line of one repository: its failure, else its warning, else the commits its main branch moved, else that
/// it is up to date.
fn fetched_row(scope: Label, repo: &str, result: &Result<SourceSync, Box<RepoError>>) -> Row {
    let prefix = format!("[{}/{repo}]", scope.name());
    match result {
        Err(error) => Row::Err(format!("{prefix} error: {}", rendered(error))),
        Ok(synced) => match &synced.warning {
            Some(warning) => Row::Err(format!("{prefix} warning: {warning}")),
            None if synced.commits > 0 => Row::Out(format!("{prefix} ok (+{})", synced.commits)),
            None => Row::Out(format!("{prefix} up to date")),
        },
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
    use crate::targets::Missing;
    use crate::termination::{GitOperation, RepoMessage, SelectionError};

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

    fn synced(commits: u64, warning: Option<&str>) -> FetchEvent {
        FetchEvent::Fetched {
            scope: Label::Project,
            repo: "api".to_owned(),
            result: Ok(SourceSync {
                commits,
                warning: warning.map(str::to_owned),
            }),
        }
    }

    fn failed() -> FetchEvent {
        FetchEvent::Fetched {
            scope: Label::Standalone,
            repo: "lib".to_owned(),
            result: Err(Box::new(RepoError {
                message: RepoMessage::GitFailure {
                    operation: GitOperation::Fetch,
                    repo: "lib".to_owned(),
                },
                program: None,
                subcommand: None,
                args: Vec::new(),
                cwd: None,
                exit: None,
                stderr: None,
            })),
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
    fn each_event_has_its_json_lines() {
        let missing = FetchEvent::TargetsMissing {
            worktrees: Vec::new(),
            standalones: vec![("lib".to_owned(), Missing::Absent)],
        };

        assert_eq!(
            documents(&missing),
            [
                json!({"type": "target_missing", "env": "standalone", "repo": "lib", "reason": "absent"})
            ]
        );
        assert_eq!(
            documents(&FetchEvent::Started),
            [json!({"type": "fetch_started"})]
        );
        assert_eq!(
            documents(&synced(2, Some("off main"))),
            [json!({
                "type": "repo_fetched", "scope": "project", "repo": "api", "success": true,
                "commits": 2, "error": null, "warning": "off main",
            })]
        );
        assert_eq!(
            documents(&failed()),
            [json!({
                "type": "repo_fetched", "scope": "standalone", "repo": "lib", "success": false,
                "commits": 0, "error": "fetch failed for lib", "warning": null,
            })]
        );
        assert_eq!(
            documents(&FetchEvent::Completed { success: false }),
            [json!({"type": "fetch_completed", "success": false})]
        );
    }

    #[test]
    fn each_event_has_its_row_on_its_stream() {
        let out = |line: &str| Some(Row::Out(line.to_owned()));
        let err = |line: &str| Some(Row::Err(line.to_owned()));

        assert_eq!(row(&FetchEvent::Started), out("→ fetching"));
        assert_eq!(row(&synced(3, None)), out("[project/api] ok (+3)"));
        assert_eq!(row(&synced(0, None)), out("[project/api] up to date"));
        assert_eq!(
            row(&synced(0, Some("off main"))),
            err("[project/api] warning: off main")
        );
        assert_eq!(
            row(&failed()),
            err("[standalone/lib] error: fetch failed for lib")
        );
        assert_eq!(
            row(&FetchEvent::Completed { success: true }),
            out("\n✓ fetch complete")
        );
        assert_eq!(
            row(&FetchEvent::Completed { success: false }),
            err("\n✗ fetch had errors")
        );
        let missing = FetchEvent::TargetsMissing {
            worktrees: Vec::new(),
            standalones: Vec::new(),
        };
        assert_eq!(row(&missing), None);
    }

    #[test]
    fn nothing_to_fetch_is_dim_on_a_terminal_and_plain_otherwise() {
        assert_eq!(nothing_to_fetch(false), "Nothing to fetch");
        assert_eq!(nothing_to_fetch(true), "\x1b[2mNothing to fetch\x1b[0m");
    }
}
