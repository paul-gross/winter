//! Merge one local ref into each selected worktree or standalone.

use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{Value, json};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::{self, Diagnostics};
use crate::merge::{
    self, AutostashStep, MergeError, MergeEvent, MergeMode, MergeOptionError, MergeResult,
    PinnedScope,
};
use crate::output;
use crate::pins::outcome::rendered;
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::refresh::Scope;
use crate::registry::Registration;
use crate::targets::{self, Pattern};
use crate::termination::{CommandError, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

/// Each option that is a flag, and its help.
const FLAGS: [(&str, &str); 9] = [
    ("standalone", "Merge into the standalone repositories only"),
    (
        "all",
        "Merge into the matched project worktrees and the standalone repositories",
    ),
    ("ff-only", "Fast-forward, and nothing else; the default"),
    (
        "merge",
        "Create a merge commit where no fast-forward is possible",
    ),
    ("no-ff", "Always create a merge commit"),
    (
        "autostash",
        "Save local changes before a merge and put them back after it",
    ),
    ("exclude-pinned", "Leave the pinned project worktrees out"),
    (
        "only-pinned",
        "Merge into the pinned project worktrees only",
    ),
    ("json", "Print each event as one line of JSON"),
];

fn args(command: clap::Command) -> clap::Command {
    let path = arguments::invocation(&command);
    let command = command
        .about("Merge a local ref into selected repositories")
        .override_usage(format!("{path} [OPTIONS] <TARGET>... <REF>\n       {path} --standalone [OPTIONS] <REF>"))
        .after_help(format!("Examples:\n  {path} beta 'origin/{{main}}'\n  {path} --standalone main"))
        .arg(
            Arg::new("tokens")
                .value_name("TARGET")
                .required(true)
                .num_args(1..)
                .action(ArgAction::Append)
                .help("Environment names or <env>/<repo> patterns, followed by REF. With --standalone, give only REF. {main} selects each repository's main branch."),
        );
    FLAGS.iter().fold(command, |command, &(name, help)| {
        command.arg(
            Arg::new(name)
                .long(name)
                .action(ArgAction::SetTrue)
                .help(help),
        )
    })
}

#[derive(Debug)]
struct Params {
    source_ref: String,
    patterns: Vec<Pattern>,
    scope: Scope,
    mode: MergeMode,
    autostash: bool,
    pinned: PinnedScope,
    json: bool,
}

/// The parsed arguments: each refused combination checked in turn, then the shape of each pattern.
fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let mut typed = arguments::repeated::<String>(matches, "tokens")?;
    let source_ref = match typed.pop() {
        Some(last) => last,
        None => arguments::required::<String>(matches, "tokens")?,
    };
    let flag = |name| matches.get_flag(name);
    let (standalone, all) = (flag("standalone"), flag("all"));
    let (exclude, only) = (flag("exclude-pinned"), flag("only-pinned"));
    let scope_of = |all| {
        Scope::of(!typed.is_empty(), standalone, all)
            .map_err(|error| Termination::Command(Box::new(CommandError::Scope(error))))
    };
    let refused = |error| Termination::Command(Box::new(CommandError::MergeOptions(error)));

    // Without `--all`, the one refusal of the scope is that of patterns with `--standalone`, which comes
    // before that of the pinned options.
    scope_of(false)?;
    if standalone && (exclude || only) {
        return Err(refused(MergeOptionError::PinnedWithStandalone));
    }
    let scope = scope_of(all)?;
    if !standalone && typed.is_empty() {
        return Err(refused(MergeOptionError::PatternRequired));
    }
    let mode = match (flag("ff-only"), flag("merge"), flag("no-ff")) {
        (_, false, false) => MergeMode::FfOnly,
        (false, true, false) => MergeMode::Merge,
        (false, false, true) => MergeMode::NoFf,
        _ => return Err(refused(MergeOptionError::ModesTogether)),
    };
    let pinned = match (exclude, only) {
        (false, false) => PinnedScope::Include,
        (true, false) => PinnedScope::Exclude,
        (false, true) => PinnedScope::Only,
        (true, true) => return Err(refused(MergeOptionError::ExcludeWithOnly)),
    };
    let patterns = targets::parse_all(&typed)
        .map_err(|error| Termination::Command(Box::new(CommandError::Selection(error))))?;
    Ok(Params {
        source_ref: source_ref.clone(),
        patterns,
        scope,
        mode,
        autostash: flag("autostash"),
        pinned,
        json: flag("json"),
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
    let terminal = cx.out_is_terminal;
    let mut results = output::Results::new(&mut *cx.out);
    let json = params.json;
    let mut started = false;
    let mut sink = |event: &MergeEvent, diagnostics: &mut Diagnostics<'_>| {
        started |= matches!(event, MergeEvent::Started { .. });
        if json {
            for document in documents(event) {
                results.event(&document)?;
            }
            if let Some(line) = cause(event) {
                diagnostics::notice(diagnostics.err, &line);
            }
            return Ok(());
        }
        match row(event, terminal) {
            Some(Row::Out(line)) => results.line(&line),
            Some(Row::Err(line)) => {
                diagnostics::notice(diagnostics.err, &line);
                Ok(())
            }
            None => Ok(()),
        }
    };
    let ended = merge::merge(
        &ports,
        &mut diagnostics,
        cx.cwd,
        &params.source_ref,
        &params.patterns,
        params.scope,
        params.mode,
        params.autostash,
        params.pinned,
        &mut sink,
    );
    let success = match ended {
        Ok(RunEnd::Completed { success }) => success,
        Ok(RunEnd::Stopped(termination)) => return termination,
        Err(MergeError::Config(error)) => return Termination::Config(error),
        Err(MergeError::EnvName(error)) => {
            return Termination::Command(Box::new(CommandError::EnvName(error)));
        }
        Err(MergeError::Selection(error)) => {
            return Termination::Command(Box::new(CommandError::Selection(error)));
        }
        Err(MergeError::RefToken(error)) => {
            return Termination::Command(Box::new(CommandError::RefToken(error)));
        }
        Err(MergeError::Internal(error)) => return Termination::Internal(error),
    };
    if !started && !json {
        let line = nothing_to_merge(terminal);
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
fn documents(event: &MergeEvent) -> Vec<Value> {
    match event {
        MergeEvent::TargetsMissing {
            worktrees,
            standalones,
        } => targets::target_missing_events(worktrees, standalones),
        MergeEvent::Started { source_ref } => {
            vec![json!({"type": "merge_started", "source_ref": source_ref})]
        }
        MergeEvent::Merged {
            scope,
            repo,
            result,
            ahead,
            behind,
        } => vec![json!({
            "type": "repo_merged",
            "scope": scope,
            "repo": repo,
            "result": result.wire_name(),
            "ahead": ahead,
            "behind": behind,
        })],
        MergeEvent::Completed { success } => {
            vec![json!({"type": "merge_completed", "success": success})]
        }
    }
}

/// The stderr row of a result that git gave a cause for. No field of an event holds the cause, so the row is
/// written under `--json` too.
fn cause(event: &MergeEvent) -> Option<String> {
    let MergeEvent::Merged {
        result:
            MergeResult::AutostashFailed { .. }
            | MergeResult::AbortFailed { .. }
            | MergeResult::Error(_),
        ..
    } = event
    else {
        return None;
    };
    match row(event, false) {
        Some(Row::Err(line)) => Some(line),
        _ => None,
    }
}

/// One human line of an event, and the stream it belongs on. Neither holds its last newline.
#[derive(Debug, PartialEq, Eq)]
enum Row {
    Out(String),
    Err(String),
}

/// The human line of one event, `terminal` being whether stdout is one; the missing targets have none, since
/// each was already warned. The line of a completion starts with a newline, which gives the blank line before
/// it.
fn row(event: &MergeEvent, terminal: bool) -> Option<Row> {
    Some(match event {
        MergeEvent::TargetsMissing { .. } => return None,
        MergeEvent::Started { source_ref } => Row::Out(format!("→ merging {source_ref}")),
        MergeEvent::Merged {
            scope,
            repo,
            result,
            ahead,
            behind,
        } => {
            let prefix = format!("[{scope}/{repo}]");
            match result {
                MergeResult::FastForwarded => Row::Out(format!("{prefix} fast-forwarded")),
                MergeResult::UpToDate => Row::Out(format!("{prefix} up-to-date")),
                MergeResult::Merged => Row::Out(format!("{prefix} merged (merge commit created)")),
                MergeResult::HeldPin { declared } => {
                    Row::Out(format!("{prefix} held @ {declared}"))
                }
                MergeResult::SkippedPinned => {
                    Row::Out(output::dim(&format!("{prefix} skipped (pinned)"), terminal))
                }
                MergeResult::Diverged => Row::Err(format!("{prefix} diverged: +{ahead}/-{behind}")),
                MergeResult::MissingRef => {
                    Row::Err(format!("{prefix} skipped: source ref not found"))
                }
                MergeResult::DirtyBlocked => Row::Err(format!(
                    "{prefix} blocked by local changes or an operation in progress"
                )),
                MergeResult::AutostashFailed {
                    step: AutostashStep::Save,
                    error,
                } => Row::Err(format!(
                    "{prefix} autostash save failed: {}",
                    rendered(error)
                )),
                MergeResult::AutostashFailed {
                    step: AutostashStep::Restore,
                    error,
                } => Row::Err(format!(
                    "{prefix} autostash restore failed, the changes remain in the stash: {}",
                    rendered(error)
                )),
                MergeResult::AbortFailed { error } => Row::Err(format!(
                    "{prefix} abort failed, the checkout is left as git left it: {}",
                    rendered(error)
                )),
                MergeResult::Error(error) => {
                    Row::Err(format!("{prefix} error: {}", rendered(error)))
                }
            }
        }
        MergeEvent::Completed { success: true } => Row::Out("\n✓ merge complete".to_owned()),
        MergeEvent::Completed { success: false } => Row::Err("\n✗ merge had errors".to_owned()),
    })
}

/// The line of a run that had no target: dim on a terminal, plain otherwise.
fn nothing_to_merge(terminal: bool) -> String {
    output::dim("Nothing to merge", terminal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refresh::ScopeError;
    use crate::targets::Missing;
    use crate::termination::{GitOperation, RepoError, RepoMessage, SelectionError};

    fn read(arguments: &[&str]) -> Result<Params, Termination> {
        let matches = args(clap::Command::new("merge").no_binary_name(true))
            .try_get_matches_from(arguments)
            .expect("accepted by the parser");
        params(&matches)
    }

    fn refused(arguments: &[&str]) -> CommandError {
        match read(arguments) {
            Err(Termination::Command(error)) => *error,
            other => panic!("{arguments:?}: {other:?}"),
        }
    }

    fn option(arguments: &[&str]) -> MergeOptionError {
        match refused(arguments) {
            CommandError::MergeOptions(error) => error,
            other => panic!("{arguments:?}: {other:?}"),
        }
    }

    fn scope(arguments: &[&str]) -> ScopeError {
        match refused(arguments) {
            CommandError::Scope(error) => error,
            other => panic!("{arguments:?}: {other:?}"),
        }
    }

    fn merged(result: MergeResult) -> MergeEvent {
        MergeEvent::Merged {
            scope: "alpha".to_owned(),
            repo: "api".to_owned(),
            result,
            ahead: 0,
            behind: 0,
        }
    }

    fn error() -> Box<RepoError> {
        Box::new(RepoError {
            message: RepoMessage::GitFailure {
                operation: GitOperation::Fetch,
                repo: "api".to_owned(),
            },
            program: None,
            subcommand: None,
            args: Vec::new(),
            cwd: None,
            exit: None,
            stderr: None,
        })
    }

    #[test]
    fn patterns_followed_by_a_ref_ask_for_a_fast_forward_of_every_selected_worktree() {
        args(clap::Command::new("merge")).debug_assert();

        let params = read(&["alpha", "beta/repo", "{main}"]).expect("parameters");

        assert_eq!(params.source_ref, "{main}");
        assert_eq!(params.patterns.len(), 2);
        assert_eq!(params.scope, Scope::Project);
        assert_eq!(params.mode, MergeMode::FfOnly);
        assert_eq!(params.pinned, PinnedScope::Include);
        assert!(!params.autostash && !params.json);
    }

    #[test]
    fn each_option_is_read_and_standalone_needs_no_pattern() {
        let params = read(&[
            "alpha",
            "--all",
            "--merge",
            "--autostash",
            "v1",
            "--only-pinned",
            "--json",
        ])
        .expect("parameters");

        assert_eq!(params.scope, Scope::All);
        assert_eq!(params.mode, MergeMode::Merge);
        assert_eq!(params.pinned, PinnedScope::Only);
        assert!(params.autostash && params.json);

        let params = read(&["v1", "--standalone", "--no-ff"]).expect("parameters");
        assert_eq!(params.scope, Scope::Standalone);
        assert_eq!(params.mode, MergeMode::NoFf);
        let params = read(&["a", "v1", "--ff-only", "--exclude-pinned"]).expect("parameters");
        assert_eq!(params.mode, MergeMode::FfOnly);
        assert_eq!(params.pinned, PinnedScope::Exclude);
    }

    #[test]
    fn a_run_without_a_ref_is_not_accepted_by_the_parser() {
        let parsed = args(clap::Command::new("merge").no_binary_name(true))
            .try_get_matches_from(Vec::<&str>::new());

        assert!(parsed.is_err());
    }

    #[test]
    fn the_combinations_are_refused_in_their_order() {
        let everything = [
            "--standalone",
            "--all",
            "--only-pinned",
            "--exclude-pinned",
            "--merge",
            "--no-ff",
        ];
        assert_eq!(
            scope(&[&["a/b/c", "x"][..], &everything].concat()),
            ScopeError::PatternsWithStandalone
        );
        assert_eq!(
            option(&[&["x"][..], &everything].concat()),
            MergeOptionError::PinnedWithStandalone
        );
        assert_eq!(
            option(&["x", "--standalone", "--exclude-pinned"]),
            MergeOptionError::PinnedWithStandalone
        );
        assert_eq!(
            scope(&["x", "--standalone", "--all", "--merge", "--no-ff"]),
            ScopeError::StandaloneWithAll
        );
        for arguments in [&["x"][..], &["x", "--all", "--merge", "--no-ff"]] {
            assert_eq!(option(arguments), MergeOptionError::PatternRequired);
        }
        for modes in [
            ["--ff-only", "--merge"],
            ["--ff-only", "--no-ff"],
            ["--merge", "--no-ff"],
        ] {
            let arguments = ["a/b/c", "x", "--exclude-pinned", "--only-pinned"];
            assert_eq!(
                option(&[&arguments[..], &modes].concat()),
                MergeOptionError::ModesTogether
            );
        }
        assert_eq!(
            option(&["a/b/c", "x", "--exclude-pinned", "--only-pinned"]),
            MergeOptionError::ExcludeWithOnly
        );
        assert!(matches!(
            refused(&["a/b/c", "x"]),
            CommandError::Selection(SelectionError::NotEnvRepo { .. })
        ));
    }

    #[test]
    fn each_event_has_its_json_lines() {
        let missing = MergeEvent::TargetsMissing {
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
            documents(&MergeEvent::Started {
                source_ref: "{main}".to_owned()
            }),
            [json!({"type": "merge_started", "source_ref": "{main}"})]
        );
        let diverged = MergeEvent::Merged {
            scope: "alpha".to_owned(),
            repo: "api".to_owned(),
            result: MergeResult::Diverged,
            ahead: 2,
            behind: 3,
        };
        assert_eq!(
            documents(&diverged),
            [json!({
                "type": "repo_merged", "scope": "alpha", "repo": "api", "result": "diverged",
                "ahead": 2, "behind": 3,
            })]
        );
        assert_eq!(
            documents(&MergeEvent::Completed { success: false }),
            [json!({"type": "merge_completed", "success": false})]
        );
    }

    #[test]
    fn each_result_has_its_name_and_its_row_on_its_stream() {
        let out = |line: &str| Row::Out(line.to_owned());
        let err = |line: &str| Row::Err(line.to_owned());
        let failed = "fetch failed for api";
        let cases = [
            (
                MergeResult::FastForwarded,
                "fast_forwarded",
                out("[alpha/api] fast-forwarded"),
            ),
            (
                MergeResult::UpToDate,
                "up_to_date",
                out("[alpha/api] up-to-date"),
            ),
            (
                MergeResult::Merged,
                "merged",
                out("[alpha/api] merged (merge commit created)"),
            ),
            (
                MergeResult::HeldPin {
                    declared: "v1".to_owned(),
                },
                "held_pin",
                out("[alpha/api] held @ v1"),
            ),
            (
                MergeResult::SkippedPinned,
                "skipped_pinned",
                out("[alpha/api] skipped (pinned)"),
            ),
            (
                MergeResult::Diverged,
                "diverged",
                err("[alpha/api] diverged: +0/-0"),
            ),
            (
                MergeResult::MissingRef,
                "skipped-missing-ref",
                err("[alpha/api] skipped: source ref not found"),
            ),
            (
                MergeResult::DirtyBlocked,
                "dirty_blocked",
                err("[alpha/api] blocked by local changes or an operation in progress"),
            ),
            (
                MergeResult::AutostashFailed {
                    step: AutostashStep::Save,
                    error: error(),
                },
                "autostash_failed",
                err(&format!("[alpha/api] autostash save failed: {failed}")),
            ),
            (
                MergeResult::AutostashFailed {
                    step: AutostashStep::Restore,
                    error: error(),
                },
                "autostash_failed",
                err(&format!(
                    "[alpha/api] autostash restore failed, the changes remain in the stash: {failed}"
                )),
            ),
            (
                MergeResult::AbortFailed { error: error() },
                "abort_failed",
                err(&format!(
                    "[alpha/api] abort failed, the checkout is left as git left it: {failed}"
                )),
            ),
            (
                MergeResult::Error(error()),
                "error",
                err(&format!("[alpha/api] error: {failed}")),
            ),
        ];
        for (result, name, expected) in cases {
            assert_eq!(result.wire_name(), name);
            assert_eq!(row(&merged(result), false), Some(expected), "{name}");
        }
    }

    #[test]
    fn a_result_with_a_cause_from_git_has_a_row_under_json_too() {
        for result in [
            MergeResult::AutostashFailed {
                step: AutostashStep::Save,
                error: error(),
            },
            MergeResult::AbortFailed { error: error() },
            MergeResult::Error(error()),
        ] {
            let line = cause(&merged(result)).expect("a row");
            assert!(line.ends_with("fetch failed for api"), "{line}");
        }
        for result in [
            MergeResult::Diverged,
            MergeResult::MissingRef,
            MergeResult::DirtyBlocked,
            MergeResult::UpToDate,
        ] {
            assert_eq!(cause(&merged(result)), None);
        }
        assert_eq!(cause(&MergeEvent::Completed { success: false }), None);
    }

    #[test]
    fn the_start_and_the_end_have_rows_and_a_skip_is_dim_on_a_terminal() {
        let started = MergeEvent::Started {
            source_ref: "{main}".to_owned(),
        };
        assert_eq!(
            row(&started, false),
            Some(Row::Out("→ merging {main}".to_owned()))
        );
        assert_eq!(
            row(&merged(MergeResult::SkippedPinned), true),
            Some(Row::Out(
                "\x1b[2m[alpha/api] skipped (pinned)\x1b[0m".to_owned()
            ))
        );
        assert_eq!(
            row(&MergeEvent::Completed { success: true }, false),
            Some(Row::Out("\n✓ merge complete".to_owned()))
        );
        assert_eq!(
            row(&MergeEvent::Completed { success: false }, false),
            Some(Row::Err("\n✗ merge had errors".to_owned()))
        );
        let missing = MergeEvent::TargetsMissing {
            worktrees: Vec::new(),
            standalones: Vec::new(),
        };
        assert_eq!(row(&missing, false), None);
        assert_eq!(nothing_to_merge(false), "Nothing to merge");
        assert_eq!(nothing_to_merge(true), "\x1b[2mNothing to merge\x1b[0m");
    }
}
