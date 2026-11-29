//! The request of one command entry's lookup and its failures. No failure carries a resolved value, a rendered
//! command, or a line of the command's output.

use std::path::Path;

use crate::config_model::EnvCommand;
use crate::programs::Exit;
use crate::termination::{call_details, repr};

/// One command entry to run.
#[derive(Clone, Copy)]
pub struct LookupRequest<'a> {
    /// `env.workspace.vars`, `env.feature.vars`, or `env.<name>.vars`.
    pub band: &'a str,
    pub key: &'a str,
    /// The command as declared, with its format, shell flag, and exports.
    pub entry: &'a EnvCommand,
    /// The variables the entry sees.
    pub visible: &'a [(String, String)],
}

/// A lookup that failed. Its text is the first line alone; the diagnostic of its ending adds the details.
///
/// `command` and `cwd` are boxed slices so that this error, and each error that holds it, is narrow enough for a
/// function to return by value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{band} key '{key}': command `{command}` {failure}")]
pub struct LookupError {
    pub band: String,
    pub key: String,
    /// The declared command, never the rendered one.
    pub command: Box<str>,
    /// The workspace root.
    pub cwd: Box<Path>,
    pub failure: LookupFailure,
}

impl LookupError {
    /// The first line, then one indented line for each detail that is present: the working directory, the
    /// exit, and the stderr.
    pub(crate) fn detailed(&self) -> String {
        let (exit, stderr) = match &self.failure {
            LookupFailure::Exit { exit, stderr } => (Some(exit.number()), Some(stderr.as_str())),
            LookupFailure::Start { cause } => (None, Some(cause.as_str())),
            LookupFailure::Timeout => (Some(-9), None),
            LookupFailure::Output(_) => (Some(0), None),
            LookupFailure::Tokenize
            | LookupFailure::Empty
            | LookupFailure::NotUtf8
            | LookupFailure::Interrupted => (None, None),
        };
        let mut lines = vec![self.to_string()];
        lines.extend(call_details(
            Some(&self.cwd),
            exit,
            stderr.filter(|text| !text.is_empty()),
        ));
        lines.join("\n")
    }
}

/// What went wrong with a lookup. It renders as what follows the command on the first line.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LookupFailure {
    /// An unbalanced quote or a trailing backslash in the declared command.
    #[error("could not be tokenized")]
    Tokenize,
    /// The command holds no word.
    #[error("rendered to an empty command line")]
    Empty,
    /// `cause` is the operating system's message alone, without the program path.
    #[error("could not be run")]
    Start { cause: String },
    /// A non-zero code or a signal; `stderr` is trimmed.
    #[error("failed")]
    Exit { exit: Exit, stderr: String },
    #[error("timed out after 30s")]
    Timeout,
    /// The stdout is not UTF-8.
    #[error("output could not be decoded as text")]
    NotUtf8,
    /// Exit 0, and output not of the declared format.
    #[error(transparent)]
    Output(OutputFault),
    /// An interrupt was pending when the call returned. It is never rendered: the invocation ends as aborted.
    #[error("was interrupted")]
    Interrupted,
}

/// Why the output of a command is not of its declared format.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OutputFault {
    /// `line` is 1-based; the line's text is never carried.
    #[error("output line {line} is not a valid dotenv KEY=VALUE line")]
    DotenvLine { line: usize },
    /// `cause` is the parser's message, which gives a position only.
    #[error("output is not valid JSON — {cause}")]
    JsonSyntax { cause: String },
    /// `found` is `array`, `string`, `number`, `boolean`, or `null`.
    #[error("output must be a flat JSON object, got {found}")]
    JsonNotObject { found: &'static str },
    #[error("output JSON key {} is not a valid env-var identifier", repr(.key))]
    JsonKey { key: String },
    /// The value of `key` is an object or an array.
    #[error("output JSON key {} is not a flat scalar", repr(.key))]
    JsonNotScalar { key: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope_env::resolve::ResolutionError;
    use crate::termination::{EnvError, Termination};

    const FIRST: &str = "env.feature.vars key 'TOKEN': command `vault read -f token` ";

    fn diagnostic(failure: LookupFailure) -> String {
        let error = LookupError {
            band: "env.feature.vars".to_owned(),
            key: "TOKEN".to_owned(),
            command: "vault read -f token".into(),
            cwd: Path::new("/ws").into(),
            failure,
        };
        let ending = Termination::Env(Box::new(EnvError::Resolution(ResolutionError::Lookup(
            error,
        ))));
        ending.diagnostic().expect("a diagnostic")
    }

    /// The size from which Clippy refuses a function that returns the error by value.
    const TOO_WIDE: usize = 128;

    #[test]
    fn the_errors_that_hold_a_lookup_error_are_narrow_enough_to_return_by_value() {
        let sizes = [
            ("LookupError", std::mem::size_of::<LookupError>()),
            ("ResolutionError", std::mem::size_of::<ResolutionError>()),
            ("EnvError", std::mem::size_of::<EnvError>()),
        ];

        for (name, size) in sizes {
            assert!(size < TOO_WIDE, "{name} is {size} bytes");
        }
    }

    #[test]
    fn each_failure_is_its_first_line_and_the_details_it_has() {
        let cases = [
            (LookupFailure::Tokenize, "could not be tokenized", ""),
            (
                LookupFailure::Empty,
                "rendered to an empty command line",
                "",
            ),
            (
                LookupFailure::Start {
                    cause: "No such file or directory".to_owned(),
                },
                "could not be run",
                "\n  stderr: No such file or directory",
            ),
            (
                LookupFailure::Exit {
                    exit: Exit::Code(2),
                    stderr: "denied\nretry later".to_owned(),
                },
                "failed",
                "\n  exit 2\n  stderr: denied\nretry later",
            ),
            (
                LookupFailure::Exit {
                    exit: Exit::Signal(15),
                    stderr: String::new(),
                },
                "failed",
                "\n  exit -15 (killed by signal 15)",
            ),
            (
                LookupFailure::Timeout,
                "timed out after 30s",
                "\n  exit -9 (killed by signal 9)",
            ),
            (
                LookupFailure::NotUtf8,
                "output could not be decoded as text",
                "",
            ),
        ];

        for (failure, what, details) in cases {
            assert_eq!(
                diagnostic(failure),
                format!("error: {FIRST}{what}\n  cwd: /ws{details}")
            );
        }
    }

    #[test]
    fn each_output_fault_is_its_first_line_with_the_cwd_and_exit_0() {
        let cases = [
            (
                OutputFault::DotenvLine { line: 3 },
                "output line 3 is not a valid dotenv KEY=VALUE line",
            ),
            (
                OutputFault::JsonSyntax {
                    cause: "expected value at line 1 column 1".to_owned(),
                },
                "output is not valid JSON — expected value at line 1 column 1",
            ),
            (
                OutputFault::JsonNotObject { found: "array" },
                "output must be a flat JSON object, got array",
            ),
            (
                OutputFault::JsonKey {
                    key: "a-b\n".to_owned(),
                },
                "output JSON key 'a-b\\n' is not a valid env-var identifier",
            ),
            (
                OutputFault::JsonNotScalar {
                    key: "NESTED".to_owned(),
                },
                "output JSON key 'NESTED' is not a flat scalar",
            ),
        ];

        for (fault, what) in cases {
            assert_eq!(
                diagnostic(LookupFailure::Output(fault)),
                format!("error: {FIRST}{what}\n  cwd: /ws\n  exit 0")
            );
        }
    }
}
