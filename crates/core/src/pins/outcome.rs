//! What a pin flow reports for one standalone, and how a repo error reads as the text of a pin reason.

use crate::termination::RepoError;

/// The result of one standalone in a pin run: the `result` of a `repo_synced` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinResult {
    /// `up_to_date`
    UpToDate,
    /// `re_pinned`: `pin_ref` is the new commit, its first 8 characters.
    RePinned,
    /// `held_pin`: `pin_ref` is the declared ref.
    HeldPin,
    /// `pinned`: `pin_ref` is the frozen commit, its first 8 characters.
    Pinned,
    /// `already_pinned`: `pin_ref` is the declared ref.
    AlreadyPinned,
    /// `refused`: `pin_ref` is the reason.
    Refused,
    /// `pin_error`: `pin_ref` is the reason.
    PinError,
}

impl PinResult {
    /// The name of the result on the wire: the `result` field of a `repo_synced` event.
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::UpToDate => "up_to_date",
            Self::RePinned => "re_pinned",
            Self::HeldPin => "held_pin",
            Self::Pinned => "pinned",
            Self::AlreadyPinned => "already_pinned",
            Self::Refused => "refused",
            Self::PinError => "pin_error",
        }
    }

    /// Whether the result is a failure: it fails its run, and its line belongs on stderr.
    pub(crate) fn failed(self) -> bool {
        matches!(self, Self::Refused | Self::PinError)
    }

    /// What the line of a standalone says of this result, after its `[standalone/<repo>]` prefix; `pin_ref` is
    /// what the result carries.
    pub(crate) fn line(self, pin_ref: &str) -> String {
        match self {
            Self::UpToDate => "up to date".to_owned(),
            Self::RePinned => format!("re-pinned → {pin_ref}"),
            Self::HeldPin => format!("held @ {pin_ref}"),
            Self::Pinned => format!("pinned → {pin_ref}"),
            Self::AlreadyPinned => format!("already pinned @ {pin_ref}"),
            Self::Refused => format!("refused: {pin_ref}"),
            Self::PinError => format!("pin error: {pin_ref}"),
        }
    }
}

/// One standalone's outcome: its name, what happened, and the text the result carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinOutcome {
    pub repo: String,
    pub result: PinResult,
    pub pin_ref: String,
}

/// `error` as Python's `str()` of the reference's repo error renders it: the message, then each detail that
/// is present on a line of its own indented by two spaces: `$ <program> <subcommand> <args>`, `cwd: <cwd>`,
/// `exit <n>` (with `(killed by signal <s>)` for a negative exit), and `stderr: <stderr, trimmed>`. The lines
/// are joined by `\n`, with none after the last.
pub fn rendered(error: &RepoError) -> String {
    let mut lines = vec![error.message.to_string()];
    if let Some(program) = &error.program {
        let command: Vec<&str> = std::iter::once(program)
            .chain(&error.subcommand)
            .chain(&error.args)
            .map(String::as_str)
            .collect();
        lines.push(format!("  $ {}", command.join(" ")));
    }
    if let Some(cwd) = &error.cwd {
        lines.push(format!("  cwd: {}", cwd.display()));
    }
    match error.exit {
        Some(exit) if exit < 0 => lines.push(format!(
            "  exit {exit} (killed by signal {})",
            exit.unsigned_abs()
        )),
        Some(exit) => lines.push(format!("  exit {exit}")),
        None => {}
    }
    if let Some(stderr) = &error.stderr {
        lines.push(format!("  stderr: {}", stderr.trim()));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::termination::{GitOperation, RepoMessage};

    fn error() -> RepoError {
        RepoError {
            message: RepoMessage::GitFailure {
                operation: GitOperation::Checkout,
                repo: "api".to_owned(),
            },
            program: Some("git".to_owned()),
            subcommand: Some("checkout".to_owned()),
            args: vec!["--detach".to_owned(), "abc".to_owned()],
            cwd: Some(PathBuf::from("/w/api")),
            exit: Some(1),
            stderr: Some("  boom\n".to_owned()),
        }
    }

    #[test]
    fn each_result_has_its_wire_name() {
        for (result, name) in [
            (PinResult::UpToDate, "up_to_date"),
            (PinResult::RePinned, "re_pinned"),
            (PinResult::HeldPin, "held_pin"),
            (PinResult::Pinned, "pinned"),
            (PinResult::AlreadyPinned, "already_pinned"),
            (PinResult::Refused, "refused"),
            (PinResult::PinError, "pin_error"),
        ] {
            assert_eq!(result.wire_name(), name, "{result:?}");
        }
    }

    #[test]
    fn each_result_has_its_line_and_only_a_refusal_and_a_pin_error_failed() {
        for (result, line, failed) in [
            (PinResult::UpToDate, "up to date", false),
            (PinResult::RePinned, "re-pinned → x", false),
            (PinResult::HeldPin, "held @ x", false),
            (PinResult::Pinned, "pinned → x", false),
            (PinResult::AlreadyPinned, "already pinned @ x", false),
            (PinResult::Refused, "refused: x", true),
            (PinResult::PinError, "pin error: x", true),
        ] {
            assert_eq!((result.line("x").as_str(), result.failed()), (line, failed));
        }
    }

    #[test]
    fn every_field_present_gives_a_line_each() {
        assert_eq!(
            rendered(&error()),
            "checkout failed for api\n  $ git checkout --detach abc\n  cwd: /w/api\n  exit 1\n  stderr: boom"
        );
    }

    #[test]
    fn a_negative_exit_names_the_signal() {
        let error = RepoError {
            exit: Some(-9),
            ..error()
        };

        assert!(rendered(&error).contains("\n  exit -9 (killed by signal 9)\n"));
    }

    #[test]
    fn absent_fields_give_no_line_and_no_trailing_newline() {
        let error = RepoError {
            program: None,
            subcommand: None,
            args: Vec::new(),
            cwd: None,
            exit: None,
            stderr: None,
            ..error()
        };

        assert_eq!(rendered(&error), error.message.to_string());
    }

    #[test]
    fn a_blank_stderr_trims_to_an_empty_line_value() {
        let error = RepoError {
            stderr: Some("\n".to_owned()),
            ..error()
        };

        assert!(rendered(&error).ends_with("\n  stderr: "));
    }
}
