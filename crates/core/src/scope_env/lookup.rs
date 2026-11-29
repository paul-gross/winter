//! The request of one command entry's lookup, the read of its output, and its failures. No failure carries a
//! resolved value, a rendered command, or a line of the command's output.

use std::fmt;
use std::path::Path;

use serde::Deserializer as _;
use serde::de::{MapAccess, Visitor};
use serde_json::value::RawValue;

use crate::config_model::{EnvCommand, EnvFormat, is_variable_name};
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

/// The values a finished lookup's stdout holds: read in the entry's format, then filtered, in output order. It
/// reads bytes and starts nothing. `key` names the one value of a `raw` entry.
///
/// The filter drops a name that starts with `_` or `WINTER_`, and a name outside `exports` when the entry
/// declares it.
pub fn read_output(
    entry: &EnvCommand,
    key: &str,
    stdout: &[u8],
) -> Result<Vec<(String, String)>, LookupFailure> {
    let text = std::str::from_utf8(stdout).map_err(|_| LookupFailure::NotUtf8)?;
    let mut values = match entry.format {
        EnvFormat::Raw => vec![(key.to_owned(), text.trim().to_owned())],
        EnvFormat::Dotenv => read_dotenv(text).map_err(LookupFailure::Output)?,
        EnvFormat::Json => read_json(text).map_err(LookupFailure::Output)?,
    };
    values.retain(|(name, _)| {
        !name.starts_with('_')
            && !name.starts_with("WINTER_")
            && entry
                .exports
                .as_ref()
                .is_none_or(|exports| exports.contains(name))
    });
    Ok(values)
}

/// `KEY=VALUE` lines. A blank line and a `#` line are skipped. A value loses one surrounding pair of quotes and
/// nothing else: no escape is read and no inline comment is removed.
fn read_dotenv(text: &str) -> Result<Vec<(String, String)>, OutputFault> {
    let mut values = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, value) = line
            .split_once('=')
            .map(|(name, value)| (name.trim(), value.trim()))
            .filter(|(name, _)| is_variable_name(name))
            .ok_or(OutputFault::DotenvLine { line: index + 1 })?;
        let unquoted = ['"', '\'']
            .into_iter()
            .find_map(|quote| value.strip_prefix(quote)?.strip_suffix(quote));
        place(
            &mut values,
            name.to_owned(),
            unquoted.unwrap_or(value).to_owned(),
        );
    }
    Ok(values)
}

/// One flat JSON object. A string is its content; every other scalar is its text as the output wrote it.
fn read_json(text: &str) -> Result<Vec<(String, String)>, OutputFault> {
    // The whole document is checked first, so that a syntax fault wins over the kind of the value.
    let document: &RawValue = serde_json::from_str(text).map_err(syntax_fault)?;
    let found = match document.get().as_bytes().first() {
        Some(b'{') => None,
        Some(b'[') => Some("array"),
        Some(b'"') => Some("string"),
        Some(b't' | b'f') => Some("boolean"),
        Some(b'n') => Some("null"),
        _ => Some("number"),
    };
    if let Some(found) = found {
        return Err(OutputFault::JsonNotObject { found });
    }
    serde_json::Deserializer::from_str(text)
        .deserialize_map(Members)
        .map_err(syntax_fault)?
        .into_iter()
        .map(|(key, value)| {
            if !is_variable_name(&key) {
                return Err(OutputFault::JsonKey { key });
            }
            let value = match value.get().as_bytes().first() {
                Some(b'{' | b'[') => return Err(OutputFault::JsonNotScalar { key }),
                Some(b'"') => read_string(text, value.get())?,
                _ => value.get().to_owned(),
            };
            Ok((key, value))
        })
        .collect()
}

/// The content of `string`, a slice of `document`. An escape that names no character is found only here, so
/// the failing string is parsed again behind blanks, for the position it has in `document`.
fn read_string(document: &str, string: &str) -> Result<String, OutputFault> {
    serde_json::from_str(string).or_else(|_| {
        let start = string.as_ptr().addr() - document.as_ptr().addr();
        let blanks = document.bytes().take(start);
        let mut placed: String = blanks
            .map(|byte| if byte == b'\n' { '\n' } else { ' ' })
            .collect();
        placed.push_str(string);
        serde_json::from_str(&placed).map_err(syntax_fault)
    })
}

/// The members of a JSON object in the order of the document, each value as the document wrote it.
struct Members;

impl<'de> Visitor<'de> for Members {
    type Value = Vec<(String, &'de RawValue)>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut members = Vec::new();
        while let Some((key, value)) = map.next_entry()? {
            place(&mut members, key, value);
        }
        Ok(members)
    }
}

/// The parser's message for a document that is not JSON, which gives a position and no text of the document.
fn syntax_fault(error: serde_json::Error) -> OutputFault {
    OutputFault::JsonSyntax {
        cause: error.to_string(),
    }
}

/// Adds a value under `name`. A repeated name takes the last value at the place of its first.
fn place<V>(values: &mut Vec<(String, V)>, name: String, value: V) {
    match values.iter_mut().find(|(held, _)| *held == name) {
        Some((_, held)) => *held = value,
        None => values.push((name, value)),
    }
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

    fn entry(format: EnvFormat, exports: Option<&[&str]>) -> EnvCommand {
        EnvCommand {
            command: "vault read -f token".to_owned(),
            format,
            shell: false,
            exports: exports.map(|names| names.iter().map(|&name| name.to_owned()).collect()),
        }
    }

    fn read(format: EnvFormat, stdout: &str) -> Result<Vec<(String, String)>, LookupFailure> {
        read_output(&entry(format, None), "TOKEN", stdout.as_bytes())
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|&(name, value)| (name.to_owned(), value.to_owned()))
            .collect()
    }

    fn fault(format: EnvFormat, stdout: &str) -> OutputFault {
        match read(format, stdout) {
            Err(LookupFailure::Output(fault)) => fault,
            other => panic!("{stdout:?} read as {other:?}"),
        }
    }

    #[test]
    fn raw_output_is_the_key_with_the_trimmed_text() {
        assert_eq!(
            read(EnvFormat::Raw, " \t two  words\nand a line \n"),
            Ok(pairs(&[("TOKEN", "two  words\nand a line")]))
        );
        assert_eq!(read(EnvFormat::Raw, ""), Ok(pairs(&[("TOKEN", "")])));
    }

    #[test]
    fn dotenv_lines_are_names_and_values_with_one_pair_of_quotes_removed() {
        let cases: [(&str, &[(&str, &str)]); 11] = [
            ("\n  \n# A=0\n  # B=0\nA = 1\n", &[("A", "1")]),
            ("A=\"x y\"", &[("A", "x y")]),
            ("A='x'", &[("A", "x")]),
            ("A= \" x \" \nB=' y\t'", &[("A", " x "), ("B", " y\t")]),
            ("A=\"x'", &[("A", "\"x'")]),
            ("A=\"", &[("A", "\"")]),
            ("A=''x''", &[("A", "'x'")]),
            ("A=1 # c", &[("A", "1 # c")]),
            ("A=a=b\\n\nB=", &[("A", "a=b\\n"), ("B", "")]),
            ("A=1\r\n\r\nB='x'\r\n", &[("A", "1"), ("B", "x")]),
            ("A=1\nB=2\nA=3", &[("A", "3"), ("B", "2")]),
        ];

        for (stdout, expected) in cases {
            assert_eq!(
                read(EnvFormat::Dotenv, stdout),
                Ok(pairs(expected)),
                "{stdout:?}"
            );
        }
    }

    #[test]
    fn a_line_that_is_no_dotenv_line_is_named_by_its_number_alone() {
        for bad in ["FOO", "export FOO=1", "=1", "a-b=1", "1A=1"] {
            let stdout = format!("# first\nA=1\n{bad}\nB=2\n");

            assert_eq!(
                fault(EnvFormat::Dotenv, &stdout),
                OutputFault::DotenvLine { line: 3 },
                "{bad:?}"
            );
        }
    }

    #[test]
    fn json_scalars_are_strings_in_the_spelling_the_output_wrote() {
        assert_eq!(
            read(
                EnvFormat::Json,
                r#"{"A":"x","B":true,"C":null,"D":1e16,"E":0.10}"#
            ),
            Ok(pairs(&[
                ("A", "x"),
                ("B", "true"),
                ("C", "null"),
                ("D", "1e16"),
                ("E", "0.10"),
            ]))
        );
        assert_eq!(
            read(
                EnvFormat::Json,
                " {\n \"Z\" : 1E+400 , \"A\" : false , \"S\" : \"a\\n\\u00e9\" ,\n \"N\" : -0 }\n"
            ),
            Ok(pairs(&[
                ("Z", "1E+400"),
                ("A", "false"),
                ("S", "a\né"),
                ("N", "-0"),
            ]))
        );
        assert_eq!(read(EnvFormat::Json, "{}"), Ok(Vec::new()));
    }

    #[test]
    fn a_repeated_json_key_takes_the_last_value_at_the_place_of_its_first() {
        assert_eq!(
            read(EnvFormat::Json, r#"{"A":{},"B":2,"A":3}"#),
            Ok(pairs(&[("A", "3"), ("B", "2")]))
        );
    }

    #[test]
    fn json_that_is_no_flat_object_of_variables_is_its_fault() {
        let not_object = |found| OutputFault::JsonNotObject { found };
        let key = |key: &str| OutputFault::JsonKey {
            key: key.to_owned(),
        };
        let not_scalar = OutputFault::JsonNotScalar {
            key: "A".to_owned(),
        };
        let cases = [
            ("[1]", not_object("array")),
            ("\"secret\"", not_object("string")),
            ("12", not_object("number")),
            ("-1", not_object("number")),
            ("true", not_object("boolean")),
            ("false", not_object("boolean")),
            ("null", not_object("null")),
            (r#"{"a-b":1}"#, key("a-b")),
            (r#"{"":1}"#, key("")),
            (r#"{"A\n":1}"#, key("A\n")),
            (r#"{"A":{}}"#, not_scalar.clone()),
            (r#"{"A":[]}"#, not_scalar),
        ];

        for (stdout, expected) in cases {
            assert_eq!(fault(EnvFormat::Json, stdout), expected, "{stdout:?}");
        }
    }

    #[test]
    fn output_that_is_not_json_is_a_syntax_fault_with_a_position_and_no_text() {
        let cases = [
            ("", "EOF while parsing a value at line 1 column 0"),
            (r#"{"A":NaN}"#, "expected value at line 1 column 6"),
            ("NaN", "expected value at line 1 column 1"),
            (r#"{"A":Infinity}"#, "expected value at line 1 column 6"),
            (
                r#"{"A":"secret""#,
                "EOF while parsing an object at line 1 column 13",
            ),
            (
                r#"{"A":1} secret"#,
                "trailing characters at line 1 column 9",
            ),
            (
                "{\n\"B\": \"é\", \"A\": \"secret\\ud800\"}",
                "unexpected end of hex escape at line 2 column 30",
            ),
        ];

        for (stdout, cause) in cases {
            assert_eq!(
                fault(EnvFormat::Json, stdout),
                OutputFault::JsonSyntax {
                    cause: cause.to_owned()
                },
                "{stdout:?}"
            );
        }
    }

    #[test]
    fn stdout_that_is_not_utf_8_is_not_decoded_in_any_format() {
        for format in [EnvFormat::Raw, EnvFormat::Dotenv, EnvFormat::Json] {
            assert_eq!(
                read_output(&entry(format, None), "TOKEN", b"A=\xff"),
                Err(LookupFailure::NotUtf8),
                "{format:?}"
            );
        }
    }

    #[test]
    fn anonymous_and_managed_names_are_dropped_in_every_format() {
        let kept = pairs(&[("B", "2"), ("A", "1")]);

        assert_eq!(
            read(EnvFormat::Dotenv, "B=2\n_X=0\nWINTER_X=0\nA=1"),
            Ok(kept.clone())
        );
        assert_eq!(
            read(EnvFormat::Json, r#"{"B":2,"_X":0,"WINTER_X":0,"A":1}"#),
            Ok(kept)
        );
        for key in ["_X", "WINTER_X"] {
            assert_eq!(
                read_output(&entry(EnvFormat::Raw, None), key, b"0"),
                Ok(Vec::new()),
                "{key}"
            );
        }
    }

    #[test]
    fn a_name_outside_the_declared_exports_is_dropped_and_the_output_order_kept() {
        let exports: &[&str] = &["A", "C", "_X", "WINTER_X"];
        let cases = [
            (EnvFormat::Dotenv, "C=3\nB=2\n_X=0\nWINTER_X=0\nA=1"),
            (
                EnvFormat::Json,
                r#"{"C":3,"B":2,"_X":0,"WINTER_X":0,"A":1}"#,
            ),
        ];

        for (format, stdout) in cases {
            assert_eq!(
                read_output(&entry(format, Some(exports)), "TOKEN", stdout.as_bytes()),
                Ok(pairs(&[("C", "3"), ("A", "1")])),
                "{format:?}"
            );
        }
        assert_eq!(
            read_output(&entry(EnvFormat::Raw, Some(exports)), "TOKEN", b"0"),
            Ok(Vec::new())
        );
        assert_eq!(
            read_output(&entry(EnvFormat::Raw, Some(exports)), "A", b"0"),
            Ok(pairs(&[("A", "0")]))
        );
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
