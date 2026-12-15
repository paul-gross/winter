//! Shared standalone pin selection and reporting.

use crate::context::Context;
use crate::diagnostics::{self, Diagnostics};
use crate::output;
use crate::pattern_match;
use crate::pins::freeze;
use crate::pins::repin::{self, PinEvent, RunEnd};
use crate::pins::{PinError, Ports};
use crate::termination::{CommandError, Termination};

pub(crate) enum Action {
    Update { autostash: bool },
    Freeze { force: bool },
}

pub(crate) fn run(
    cx: &mut Context<'_>,
    patterns: &[&String],
    action: Action,
    json: bool,
) -> Termination {
    let repos = match repositories(patterns) {
        Ok(repos) => repos,
        Err(ending) => return ending,
    };
    let mut diagnostics = Diagnostics {
        err: &mut *cx.err,
        log: cx.log,
    };
    let ports = Ports {
        files: cx.files,
        writer: cx.file_writer,
        programs: cx.programs,
        tracer: cx.tracer,
    };
    let mut results = output::Results::new(&mut *cx.out);
    let terminal = cx.out_is_terminal;
    let mut synced = false;
    let mut sink = |event: &PinEvent, diagnostics: &mut Diagnostics<'_>| {
        if json {
            return results.event(&document(event));
        }
        match row(event) {
            Row::Out(line) => results.line(&line)?,
            Row::Err(line) => diagnostics::notice(diagnostics.err, &line),
        }
        match event {
            PinEvent::Synced(_) => synced = true,
            PinEvent::Completed { .. } if !synced => results.line(&nothing_to_update(terminal))?,
            PinEvent::Started | PinEvent::Completed { .. } => {}
        }
        Ok(())
    };
    let ended = match action {
        Action::Update { autostash } => repin::repin(
            ports,
            cx.env,
            &mut diagnostics,
            cx.cwd,
            &repos,
            autostash,
            &mut sink,
        ),
        Action::Freeze { force } => {
            freeze::freeze(ports, &mut diagnostics, cx.cwd, &repos, force, &mut sink)
        }
    };
    match ended {
        Ok(RunEnd::Completed { success: true }) => Termination::Success,
        Ok(RunEnd::Completed { success: false }) => Termination::Reported,
        Ok(RunEnd::Stopped(termination)) => termination,
        Err(PinError::Repo(error)) => Termination::Repo(error),
        Err(PinError::Config(error)) => Termination::Config(error),
        Err(PinError::Internal(error)) => Termination::Internal(error),
    }
}

fn repositories(patterns: &[&String]) -> Result<Vec<String>, Termination> {
    for &pattern in patterns {
        pattern_match::bare_name(pattern)
            .map_err(|error| Termination::Command(Box::new(CommandError::Selection(error))))?;
    }
    Ok(patterns.iter().map(|&pattern| pattern.clone()).collect())
}

/// The `--json` line of one event.
fn document(event: &PinEvent) -> serde_json::Value {
    match event {
        PinEvent::Started => serde_json::json!({"type": "pull_started"}),
        PinEvent::Synced(outcome) => serde_json::json!({
            "type": "repo_synced",
            "scope": "standalone",
            "repo": outcome.repo,
            "result": outcome.result.wire_name(),
            "commits": 0,
            "ahead": 0,
            "behind": 0,
            "pin_ref": outcome.pin_ref,
        }),
        PinEvent::Completed { success } => {
            serde_json::json!({"type": "pull_completed", "success": success})
        }
    }
}

/// One human line of an event, and the stream it belongs on. Neither holds its last newline.
#[derive(Debug, PartialEq, Eq)]
enum Row {
    Out(String),
    Err(String),
}

/// The human line of one event. The line of a completion starts with a newline, which gives the blank line
/// before it.
fn row(event: &PinEvent) -> Row {
    match event {
        PinEvent::Started => Row::Out("→ pulling".to_owned()),
        PinEvent::Synced(outcome) => {
            let line = format!(
                "[standalone/{}] {}",
                outcome.repo,
                outcome.result.line(&outcome.pin_ref)
            );
            if outcome.result.failed() {
                Row::Err(line)
            } else {
                Row::Out(line)
            }
        }
        PinEvent::Completed { success: true } => Row::Out("\n✓ pull complete".to_owned()),
        PinEvent::Completed { success: false } => Row::Err("\n✗ pull had errors".to_owned()),
    }
}

/// The line of a run that reached no standalone: dim on a terminal, plain otherwise.
fn nothing_to_update(terminal: bool) -> String {
    output::dim("Nothing to update", terminal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pins::outcome::{PinOutcome, PinResult};
    use crate::termination::SelectionError;

    fn read(patterns: &[&str]) -> Result<Vec<String>, Termination> {
        let patterns = patterns
            .iter()
            .map(|&pattern| pattern.to_owned())
            .collect::<Vec<_>>();
        repositories(&patterns.iter().collect::<Vec<_>>())
    }

    fn synced(result: PinResult, pin_ref: &str) -> PinEvent {
        PinEvent::Synced(PinOutcome {
            repo: "lib".to_owned(),
            result,
            pin_ref: pin_ref.to_owned(),
        })
    }

    #[test]
    fn preserves_pattern_order() {
        assert_eq!(
            read(&["b", "lib-[ab]", "a*"]).expect("valid patterns"),
            ["b", "lib-[ab]", "a*"]
        );
    }

    #[test]
    fn an_empty_repo_is_refused_as_an_empty_pattern() {
        let termination = read(&["lib", ""]).expect_err("a refusal");

        assert!(
            matches!(
                &termination,
                Termination::Command(error)
                    if matches!(**error, CommandError::Selection(SelectionError::EmptyPattern))
            ),
            "{termination:?}"
        );
        assert_eq!(termination.exit_code(), 1);
    }

    #[test]
    fn the_first_repo_that_holds_a_slash_is_refused_by_name() {
        let termination = read(&["lib", "a/b", "c/d", ""]).expect_err("a refusal");

        assert!(
            matches!(
                &termination,
                Termination::Command(error) if matches!(
                    &**error,
                    CommandError::Selection(SelectionError::NotBareName { pattern }) if pattern == "a/b"
                )
            ),
            "{termination:?}"
        );
    }

    #[test]
    fn each_event_has_its_json_line() {
        assert_eq!(
            document(&PinEvent::Started),
            serde_json::json!({"type": "pull_started"})
        );
        assert_eq!(
            document(&synced(PinResult::RePinned, "0123abcd")),
            serde_json::json!({
                "type": "repo_synced",
                "scope": "standalone",
                "repo": "lib",
                "result": "re_pinned",
                "commits": 0,
                "ahead": 0,
                "behind": 0,
                "pin_ref": "0123abcd",
            })
        );
        assert_eq!(
            document(&synced(PinResult::UpToDate, ""))["pin_ref"],
            serde_json::json!("")
        );
        for success in [true, false] {
            assert_eq!(
                document(&PinEvent::Completed { success }),
                serde_json::json!({"type": "pull_completed", "success": success})
            );
        }
    }

    #[test]
    fn the_start_and_the_results_that_are_no_failure_are_rows_of_stdout() {
        let out = |line: &str| Row::Out(line.to_owned());

        assert_eq!(row(&PinEvent::Started), out("→ pulling"));
        assert_eq!(
            row(&synced(PinResult::UpToDate, "")),
            out("[standalone/lib] up to date")
        );
        assert_eq!(
            row(&synced(PinResult::RePinned, "0123abcd")),
            out("[standalone/lib] re-pinned → 0123abcd")
        );
        assert_eq!(
            row(&synced(PinResult::HeldPin, "v1")),
            out("[standalone/lib] held @ v1")
        );
        assert_eq!(
            row(&synced(PinResult::Pinned, "0123abcd")),
            out("[standalone/lib] pinned → 0123abcd")
        );
        assert_eq!(
            row(&synced(PinResult::AlreadyPinned, "v1")),
            out("[standalone/lib] already pinned @ v1")
        );
    }

    #[test]
    fn a_pin_error_and_a_refusal_are_rows_of_stderr() {
        assert_eq!(
            row(&synced(PinResult::PinError, "the reason\n  cwd: /w/lib")),
            Row::Err("[standalone/lib] pin error: the reason\n  cwd: /w/lib".to_owned())
        );
        assert_eq!(
            row(&synced(PinResult::Refused, "the reason")),
            Row::Err("[standalone/lib] refused: the reason".to_owned())
        );
    }

    #[test]
    fn a_completion_follows_a_blank_line_on_stdout_when_it_succeeded_and_on_stderr_otherwise() {
        assert_eq!(
            row(&PinEvent::Completed { success: true }),
            Row::Out("\n✓ pull complete".to_owned())
        );
        assert_eq!(
            row(&PinEvent::Completed { success: false }),
            Row::Err("\n✗ pull had errors".to_owned())
        );
    }

    #[test]
    fn nothing_to_update_is_dim_on_a_terminal_and_plain_otherwise() {
        assert_eq!(nothing_to_update(false), "Nothing to update");
        assert_eq!(nothing_to_update(true), "\x1b[2mNothing to update\x1b[0m");
    }
}
