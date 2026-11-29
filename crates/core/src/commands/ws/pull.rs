//! `ws pull`: refreshes each selected project once and brings each selected worktree and standalone up to its
//! own upstream.

use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{Value, json};

use crate::arguments;
use crate::context::Context;
use crate::diagnostics::{self, Diagnostics};
use crate::output;
use crate::pins::outcome::{PinResult, rendered};
use crate::pins::repin::RunEnd;
use crate::ports::Ports;
use crate::refresh::{
    self, AutostashStep, Fallback, Label, PullEvent, PullModeError, RefreshError, Scope,
    SyncResult, Synced,
};
use crate::registry::Registration;
use crate::targets::{self, Pattern};
use crate::termination::{CommandError, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

/// The hint that follows a fast-forward-only run which left a target diverged.
const DIVERGED_HINT: &str = "retry with --merge or --rebase, or resolve with raw git";

fn args(command: clap::Command) -> clap::Command {
    let flag = |name: &'static str, help: &'static str| {
        Arg::new(name)
            .long(name)
            .action(ArgAction::SetTrue)
            .help(help)
    };
    command
        .about("Fetch and integrate matched project worktrees")
        .arg(
            Arg::new("patterns")
                .value_name("PATTERNS")
                .num_args(1..)
                .action(ArgAction::Append)
                .help(
                    "The worktrees to pull, as <env>/<repo> patterns; every one when none is given",
                ),
        )
        .arg(flag("standalone", "Pull the standalone repositories only"))
        .arg(flag(
            "all",
            "Pull the matched project worktrees and the standalone repositories",
        ))
        .arg(flag("ff-only", "Only fast-forward; the default"))
        .arg(flag("merge", "Merge where a fast-forward is refused"))
        .arg(flag("rebase", "Rebase where a fast-forward is refused"))
        .arg(flag(
            "autostash",
            "Stash a dirty working tree while integrating, and restore it after",
        ))
        .arg(flag("json", "Print each event as one line of JSON"))
}

#[derive(Debug)]
struct Params {
    patterns: Vec<Pattern>,
    scope: Scope,
    fallback: Fallback,
    autostash: bool,
    json: bool,
}

/// The parsed arguments: the combination of patterns and scope options checked, then that of the modes, then
/// the shape of each pattern.
fn params(matches: &ArgMatches) -> Result<Params, Termination> {
    let typed = arguments::repeated::<String>(matches, "patterns")?;
    let scope = Scope::of(
        !typed.is_empty(),
        matches.get_flag("standalone"),
        matches.get_flag("all"),
    )
    .map_err(|error| Termination::Command(Box::new(CommandError::Scope(error))))?;
    let fallback = match (
        matches.get_flag("ff-only"),
        matches.get_flag("merge"),
        matches.get_flag("rebase"),
    ) {
        (_, false, false) => Fallback::None,
        (false, true, false) => Fallback::Merge,
        (false, false, true) => Fallback::Rebase,
        _ => {
            return Err(Termination::Command(Box::new(CommandError::PullMode(
                PullModeError::MoreThanOne,
            ))));
        }
    };
    let patterns = targets::parse_all(&typed)
        .map_err(|error| Termination::Command(Box::new(CommandError::Selection(error))))?;
    Ok(Params {
        patterns,
        scope,
        fallback,
        autostash: matches.get_flag("autostash"),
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
    let mut diverged = false;
    let mut sink = |event: &PullEvent, diagnostics: &mut Diagnostics<'_>| {
        started |= matches!(event, PullEvent::Started);
        diverged |= matches!(
            event,
            PullEvent::Synced(synced) if synced.result == SyncResult::Diverged
        );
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
    let ended = refresh::pull(
        &ports,
        cx.env,
        &mut diagnostics,
        cx.cwd,
        &params.patterns,
        params.scope,
        params.fallback,
        params.autostash,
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
    if !json {
        let last = if !started {
            Some(nothing_to_pull(cx.out_is_terminal))
        } else {
            hint(success, params.fallback, diverged, cx.out_is_terminal)
        };
        if let Some(line) = last
            && let Err(termination) = results.line(&line)
        {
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
fn documents(event: &PullEvent) -> Vec<Value> {
    match event {
        PullEvent::TargetsMissing {
            worktrees,
            standalones,
        } => targets::target_missing_events(worktrees, standalones),
        PullEvent::Started => vec![json!({"type": "pull_started"})],
        PullEvent::RefreshFailed { scope, repo, error } => vec![json!({
            "type": "refresh_failed",
            "scope": scope.name(),
            "repo": repo,
            "error": rendered(error),
        })],
        PullEvent::SourceWarning { repo, warning } => vec![json!({
            "type": "source_checkout_warning",
            "repo": repo,
            "warning": warning,
        })],
        PullEvent::Synced(synced) => vec![json!({
            "type": "repo_synced",
            "scope": synced.scope,
            "repo": synced.repo,
            "result": synced.result.wire_name(),
            "commits": synced.commits,
            "ahead": synced.ahead,
            "behind": synced.behind,
            "pin_ref": synced.pin_ref,
        })],
        PullEvent::Completed { success } => {
            vec![json!({"type": "pull_completed", "success": success})]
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
fn row(event: &PullEvent) -> Option<Row> {
    Some(match event {
        PullEvent::TargetsMissing { .. } => return None,
        PullEvent::Started => Row::Out("→ pulling".to_owned()),
        PullEvent::RefreshFailed { scope, repo, error } => Row::Err(format!(
            "[{}/{repo}] refresh failed: {}",
            scope.name(),
            rendered(error)
        )),
        PullEvent::SourceWarning { repo, warning } => {
            Row::Err(format!("[project/{repo}] warning: {warning}"))
        }
        PullEvent::Synced(synced) => synced_row(synced),
        PullEvent::Completed { success: true } => Row::Out("\n✓ pull complete".to_owned()),
        PullEvent::Completed { success: false } => Row::Err("\n✗ pull had errors".to_owned()),
    })
}

/// The line of one target.
fn synced_row(synced: &Synced) -> Row {
    let prefix = format!("[{}/{}]", synced.scope, synced.repo);
    let detail = &synced.pin_ref;
    let failed = |what: &str| Row::Err(format!("{prefix} {what}"));
    match synced.result {
        SyncResult::UpToDate
        | SyncResult::FastForwarded
        | SyncResult::Merged
        | SyncResult::Rebased => Row::Out(format!(
            "{prefix} {} (+{})",
            synced.result.wire_name(),
            synced.commits
        )),
        SyncResult::Diverged => failed(&format!("diverged: +{}/-{}", synced.ahead, synced.behind)),
        SyncResult::NoUpstream if synced.label == Label::Standalone => failed("no upstream"),
        SyncResult::NoUpstream => Row::Out(format!("{prefix} no upstream")),
        SyncResult::Pin(pin) => match pin {
            PinResult::HeldPin => Row::Out(format!("{prefix} held @ {detail}")),
            PinResult::RePinned => Row::Out(format!("{prefix} re-pinned → {detail}")),
            PinResult::PinError => failed(&format!("pin error: {detail}")),
            PinResult::Refused => failed(&format!("refused: {detail}")),
            PinResult::UpToDate => Row::Out(format!("{prefix} up to date")),
            PinResult::Pinned => Row::Out(format!("{prefix} pinned → {detail}")),
            PinResult::AlreadyPinned => Row::Out(format!("{prefix} already pinned @ {detail}")),
        },
        SyncResult::MissingRef => failed("missing ref: the upstream names no commit"),
        SyncResult::DirtyBlocked => failed("blocked by local changes or an operation in progress"),
        SyncResult::AutostashFailed(step) => failed(autostash_failure(step)),
        SyncResult::AbortFailed => {
            failed("abort failed; the checkout is left as git left it, resolve it with raw git")
        }
        SyncResult::Error => failed("error"),
    }
}

/// The line of a run that had no target: dim on a terminal, plain otherwise.
fn nothing_to_pull(terminal: bool) -> String {
    output::dim("Nothing to pull", terminal)
}

/// The hint of a run that did not succeed and left a target diverged under the fast-forward alone.
fn hint(success: bool, fallback: Fallback, diverged: bool, terminal: bool) -> Option<String> {
    (!success && diverged && fallback == Fallback::None)
        .then(|| output::dim(DIVERGED_HINT, terminal))
}

/// What happened to the changes an autostash could not handle.
fn autostash_failure(step: AutostashStep) -> &'static str {
    match step {
        AutostashStep::Save => "autostash save failed; nothing was integrated",
        AutostashStep::Restore => "autostash restore failed; the changes remain in the stash",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refresh::ScopeError;
    use crate::targets::Missing;
    use crate::termination::{GitOperation, RepoError, RepoMessage, SelectionError};

    fn parsed(arguments: &[&str]) -> Result<ArgMatches, clap::Error> {
        args(clap::Command::new("pull").no_binary_name(true)).try_get_matches_from(arguments)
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

    fn synced(label: Label, result: SyncResult) -> Synced {
        Synced {
            label,
            scope: match label {
                Label::Project => "alpha".to_owned(),
                Label::Standalone => "standalone".to_owned(),
            },
            repo: "api".to_owned(),
            result,
            upstream: None,
            commits: 2,
            ahead: 1,
            behind: 3,
            pin_ref: "v1".to_owned(),
        }
    }

    fn row_of(result: SyncResult) -> Row {
        synced_row(&synced(Label::Project, result))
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
    fn no_argument_asks_for_a_fast_forward_of_every_project_worktree_in_text() {
        args(clap::Command::new("pull")).debug_assert();

        let params = read(&[]).expect("parameters");

        assert!(params.patterns.is_empty());
        assert_eq!(
            (params.scope, params.fallback, params.autostash, params.json),
            (Scope::Project, Fallback::None, false, false)
        );
    }

    #[test]
    fn each_mode_option_gives_its_fallback() {
        for (option, fallback) in [
            ("--ff-only", Fallback::None),
            ("--merge", Fallback::Merge),
            ("--rebase", Fallback::Rebase),
        ] {
            assert_eq!(read(&[option]).expect("parameters").fallback, fallback);
        }
        let params = read(&["alpha", "--all", "--autostash", "--json"]).expect("parameters");
        assert_eq!(params.patterns.len(), 1);
        assert_eq!(
            (params.scope, params.autostash, params.json),
            (Scope::All, true, true)
        );
    }

    #[test]
    fn the_scope_is_refused_before_the_modes_and_the_modes_before_the_pattern_shape() {
        assert!(matches!(
            refused(&["a", "--standalone", "--merge", "--rebase"]),
            CommandError::Scope(ScopeError::PatternsWithStandalone)
        ));
        for options in [
            ["--ff-only", "--merge"],
            ["--ff-only", "--rebase"],
            ["--merge", "--rebase"],
        ] {
            assert!(matches!(
                refused(&[&["a/b/c"][..], &options[..]].concat()),
                CommandError::PullMode(PullModeError::MoreThanOne)
            ));
        }
        assert!(matches!(
            refused(&["a/b/c", "--merge"]),
            CommandError::Selection(SelectionError::NotEnvRepo { .. })
        ));
    }

    #[test]
    fn each_event_has_its_json_lines() {
        let missing = PullEvent::TargetsMissing {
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
            documents(&PullEvent::Started),
            [json!({"type": "pull_started"})]
        );
        assert_eq!(
            documents(&PullEvent::RefreshFailed {
                scope: Label::Project,
                repo: "api".to_owned(),
                error: error(),
            }),
            [json!({
                "type": "refresh_failed", "scope": "project", "repo": "api",
                "error": "fetch failed for api",
            })]
        );
        assert_eq!(
            documents(&PullEvent::SourceWarning {
                repo: "api".to_owned(),
                warning: "off main".to_owned(),
            }),
            [json!({"type": "source_checkout_warning", "repo": "api", "warning": "off main"})]
        );
        assert_eq!(
            documents(&PullEvent::Synced(synced(
                Label::Project,
                SyncResult::AutostashFailed(AutostashStep::Save)
            ))),
            [json!({
                "type": "repo_synced", "scope": "alpha", "repo": "api", "result": "autostash_failed",
                "commits": 2, "ahead": 1, "behind": 3, "pin_ref": "v1",
            })]
        );
        assert_eq!(
            documents(&PullEvent::Completed { success: false }),
            [json!({"type": "pull_completed", "success": false})]
        );
    }

    #[test]
    fn each_result_has_its_row_on_its_stream() {
        let out = |line: &str| Row::Out(format!("[alpha/api] {line}"));
        let err = |line: &str| Row::Err(format!("[alpha/api] {line}"));

        assert_eq!(row_of(SyncResult::UpToDate), out("up_to_date (+2)"));
        assert_eq!(
            row_of(SyncResult::FastForwarded),
            out("fast_forwarded (+2)")
        );
        assert_eq!(row_of(SyncResult::Merged), out("merged (+2)"));
        assert_eq!(row_of(SyncResult::Rebased), out("rebased (+2)"));
        assert_eq!(row_of(SyncResult::Diverged), err("diverged: +1/-3"));
        assert_eq!(row_of(SyncResult::NoUpstream), out("no upstream"));
        assert_eq!(
            synced_row(&synced(Label::Standalone, SyncResult::NoUpstream)),
            Row::Err("[standalone/api] no upstream".to_owned())
        );
        assert_eq!(
            row_of(SyncResult::Pin(PinResult::HeldPin)),
            out("held @ v1")
        );
        assert_eq!(
            row_of(SyncResult::Pin(PinResult::RePinned)),
            out("re-pinned → v1")
        );
        assert_eq!(
            row_of(SyncResult::Pin(PinResult::PinError)),
            err("pin error: v1")
        );
        assert_eq!(
            row_of(SyncResult::MissingRef),
            err("missing ref: the upstream names no commit")
        );
        assert_eq!(
            row_of(SyncResult::DirtyBlocked),
            err("blocked by local changes or an operation in progress")
        );
        assert_eq!(
            row_of(SyncResult::AutostashFailed(AutostashStep::Save)),
            err("autostash save failed; nothing was integrated")
        );
        assert_eq!(
            row_of(SyncResult::AutostashFailed(AutostashStep::Restore)),
            err("autostash restore failed; the changes remain in the stash")
        );
        assert_eq!(
            row_of(SyncResult::AbortFailed),
            err("abort failed; the checkout is left as git left it, resolve it with raw git")
        );
        assert_eq!(row_of(SyncResult::Error), err("error"));
    }

    #[test]
    fn the_events_of_the_run_have_their_rows() {
        assert_eq!(
            row(&PullEvent::Started),
            Some(Row::Out("→ pulling".to_owned()))
        );
        assert_eq!(
            row(&PullEvent::RefreshFailed {
                scope: Label::Standalone,
                repo: "lib".to_owned(),
                error: error(),
            }),
            Some(Row::Err(
                "[standalone/lib] refresh failed: fetch failed for api".to_owned()
            ))
        );
        assert_eq!(
            row(&PullEvent::SourceWarning {
                repo: "api".to_owned(),
                warning: "off main".to_owned(),
            }),
            Some(Row::Err("[project/api] warning: off main".to_owned()))
        );
        assert_eq!(
            row(&PullEvent::Completed { success: true }),
            Some(Row::Out("\n✓ pull complete".to_owned()))
        );
        assert_eq!(
            row(&PullEvent::Completed { success: false }),
            Some(Row::Err("\n✗ pull had errors".to_owned()))
        );
    }

    #[test]
    fn the_hint_follows_only_a_failed_fast_forward_run_with_a_diverged_target() {
        assert_eq!(
            hint(false, Fallback::None, true, false),
            Some(DIVERGED_HINT.to_owned())
        );
        assert_eq!(
            hint(false, Fallback::None, true, true),
            Some(format!("\x1b[2m{DIVERGED_HINT}\x1b[0m"))
        );
        assert_eq!(hint(true, Fallback::None, true, false), None);
        assert_eq!(hint(false, Fallback::Merge, true, false), None);
        assert_eq!(hint(false, Fallback::None, false, false), None);
    }

    #[test]
    fn nothing_to_pull_is_dim_on_a_terminal_and_plain_otherwise() {
        assert_eq!(nothing_to_pull(false), "Nothing to pull");
        assert_eq!(nothing_to_pull(true), "\x1b[2mNothing to pull\x1b[0m");
    }
}
