//! The request of one command entry's lookup, the run of its command, the read of its output, and its failures.
//! No failure carries a resolved value, a rendered command, or a line of the command's output.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::Path;
use std::time::Duration;

use serde::Deserializer as _;
use serde::de::{MapAccess, Visitor};
use serde_json::value::RawValue;

use crate::config_model::{EnvCommand, EnvFormat, is_variable_name};
use crate::process::Interrupts;
use crate::programs::{Call, Exit, Group, Program, RunPrograms, Stdin, is_timeout_ending};
use crate::scope_env::MANAGED_NAMES;
use crate::scope_env::resolve::{Substitute, render};
use crate::termination::{call_details, repr};

/// How long the command of an entry may run, whatever the entry declares.
const TIMEOUT: Duration = Duration::from_secs(30);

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
    /// An unbalanced quote or a trailing backslash in the declared command. Also what a caller of
    /// [`run_lookup`] that broke its precondition is answered.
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

/// Runs the command of `request.entry` in `root` and answers the values of its output, as [`read_output`] reads
/// and filters them.
///
/// With `shell = false` the declared command is split into words as Python's `shlex.split` does in POSIX mode
/// without comments, the references of each word are then rendered, and the words are run as an argument vector,
/// so a value is never split or read by a shell. Only a reference the declared command holds is rendered: text
/// that reads as one once quotes or backslashes are removed, as `'$'{A}` does, is passed as it is. With
/// `shell = true` the declared command is rendered whole and given to the shell.
///
/// The child has the environment of the invocation without the managed names, with `request.visible` laid over
/// it, and an empty stdin. It is killed after 30 s. It leads a group of its own, or shares that of this process
/// when the process has a controlling terminal, so that what the command asks there can be answered. The stderr
/// of a command that succeeds is dropped. An interrupt noted in `interrupts` ends the child, and the answer is
/// then [`LookupFailure::Interrupted`], however the call ended.
///
/// Nothing is traced or logged: no tracer and no log is taken.
///
/// Precondition: the references of the declared command render over `request.visible`. The caller refuses one
/// that does not, with its token, offset, or missing name, before it asks for the lookup.
pub fn run_lookup(
    programs: &dyn RunPrograms,
    interrupts: &Interrupts,
    root: &Path,
    request: &LookupRequest<'_>,
) -> Result<Vec<(String, String)>, LookupError> {
    look_up(programs, interrupts, root, request).map_err(|failure| LookupError {
        band: request.band.to_owned(),
        key: request.key.to_owned(),
        command: request.entry.command.as_str().into(),
        cwd: root.into(),
        failure,
    })
}

/// [`run_lookup`], failing with what went wrong alone.
fn look_up(
    programs: &dyn RunPrograms,
    interrupts: &Interrupts,
    root: &Path,
    request: &LookupRequest<'_>,
) -> Result<Vec<(String, String)>, LookupFailure> {
    let entry = request.entry;
    let (program, args) = if entry.shell {
        let line = rendered(&entry.command, request.visible)?;
        (Program::Shell, vec![line])
    } else {
        let words = split_words(&entry.command).ok_or(LookupFailure::Tokenize)?;
        if words.is_empty() {
            return Err(LookupFailure::Empty);
        }
        // Each piece is a stretch of the declared command, so a reference within one is a declared reference.
        let words = words
            .iter()
            .map(|pieces| {
                pieces
                    .iter()
                    .map(|piece| rendered(piece, request.visible))
                    .collect::<Result<String, _>>()
            })
            .collect::<Result<_, _>>()?;
        (Program::Argv, words)
    };
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    let env: Vec<(&OsStr, &OsStr)> = request
        .visible
        .iter()
        .map(|(name, value)| (OsStr::new(name), OsStr::new(value)))
        .collect();
    let remove = MANAGED_NAMES.map(OsStr::new);
    let call = Call {
        program,
        args: &args,
        cwd: root,
        timeout: Some(TIMEOUT),
        env: &env,
        remove: &remove,
        stdin: Stdin::Null,
        group: if programs.has_controlling_terminal() {
            Group::Shared
        } else {
            Group::Own
        },
        interrupts: Some(interrupts),
    };
    let ended = programs.run(&call);
    if interrupts.pending() {
        return Err(LookupFailure::Interrupted);
    }
    let finished = ended.map_err(|error| LookupFailure::Start {
        cause: system_message(&error),
    })?;
    if is_timeout_ending(&call, &finished) {
        return Err(LookupFailure::Timeout);
    }
    if finished.exit != Exit::Code(0) {
        return Err(LookupFailure::Exit {
            exit: finished.exit,
            stderr: String::from_utf8_lossy(&finished.stderr).trim().to_owned(),
        });
    }
    read_output(entry, request.key, &finished.stdout)
}

/// `template` with each reference replaced by its value in `visible`.
fn rendered(template: &str, visible: &[(String, String)]) -> Result<String, LookupFailure> {
    render(template, |name| {
        visible
            .iter()
            .find(|(held, _)| held == name)
            .map(|(_, value)| Substitute::Text(value))
    })
    .map_err(|_| LookupFailure::Tokenize)
}

/// A word of a command, in the pieces that stood unbroken in it: a quote or a backslash that is removed ends one
/// piece and starts the next.
type Word = Vec<String>;

/// The words of `command`, as Python's `shlex.split` gives them in POSIX mode without comments, or `None` for a
/// quote that is not closed and for a backslash that ends the command.
///
/// Words are separated by space, tab, carriage return, and newline, and by nothing else. Outside quotes a
/// backslash makes the next character literal, a newline included. Inside `'…'` nothing is an escape. Inside
/// `"…"` only `\"` and `\\` are escapes, and any other backslash stays. `#` is an ordinary character.
fn split_words(command: &str) -> Option<Vec<Word>> {
    let mut words = Vec::new();
    // `Some` once a word has begun, which an empty pair of quotes does.
    let mut word: Option<Word> = None;
    let mut characters = command.chars();
    while let Some(character) = characters.next() {
        match character {
            ' ' | '\t' | '\r' | '\n' => words.extend(word.take()),
            '\\' => keep(cut(&mut word), characters.next()?),
            '\'' => {
                cut(&mut word);
                loop {
                    match characters.next()? {
                        '\'' => break,
                        quoted => keep(word.get_or_insert_default(), quoted),
                    }
                }
                cut(&mut word);
            }
            '"' => {
                cut(&mut word);
                loop {
                    match characters.next()? {
                        '"' => break,
                        '\\' => match characters.next()? {
                            escaped @ ('"' | '\\') => keep(cut(&mut word), escaped),
                            other => {
                                let word = word.get_or_insert_default();
                                keep(word, '\\');
                                keep(word, other);
                            }
                        },
                        quoted => keep(word.get_or_insert_default(), quoted),
                    }
                }
                cut(&mut word);
            }
            plain => keep(word.get_or_insert_default(), plain),
        }
    }
    words.extend(word);
    Some(words)
}

/// Starts a new piece of `word`, beginning the word when none has, where a character of the command is removed.
fn cut(word: &mut Option<Word>) -> &mut Word {
    let word = word.get_or_insert_default();
    word.push(String::new());
    word
}

/// Adds `character` to the last piece of `word`.
fn keep(word: &mut Word, character: char) {
    match word.last_mut() {
        Some(piece) => piece.push(character),
        None => word.push(character.into()),
    }
}

/// The message of the operating system alone, without the number the standard library puts after it.
fn system_message(error: &io::Error) -> String {
    let mut message = error.to_string();
    if let Some(code) = error.raw_os_error() {
        let number = format!(" (os error {code})");
        if message.ends_with(&number) {
            message.truncate(message.len() - number.len());
        }
    }
    message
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
    use std::sync::Mutex;

    use super::*;
    use crate::programs::{Finished, timeout_line};
    use crate::scope_env::resolve::ResolutionError;
    use crate::termination::{EnvError, Termination};
    use crate::trace::{CommandTracer, OperationSpan, TraceLog};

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

    /// The words of `command`, each with its pieces joined.
    fn joined(command: &str) -> Option<Vec<String>> {
        Some(
            split_words(command)?
                .iter()
                .map(|pieces| pieces.concat())
                .collect(),
        )
    }

    #[test]
    fn a_command_is_split_into_the_words_python_splits_it_into() {
        let cases: [(&str, &[&str]); 18] = [
            ("", &[]),
            (" \t\r\n ", &[]),
            ("vault  read -f token", &["vault", "read", "-f", "token"]),
            ("a\tb\rc\nd", &["a", "b", "c", "d"]),
            ("a\u{b}b\u{c}c\u{a0}d", &["a\u{b}b\u{c}c\u{a0}d"]),
            ("#x y", &["#x", "y"]),
            ("''", &[""]),
            (r#""""#, &[""]),
            ("a '' b", &["a", "", "b"]),
            (r#"a'b c'"d e"f"#, &["ab cd ef"]),
            (r"'a\' b", &[r"a\", "b"]),
            (r#""a\$b""#, &[r"a\$b"]),
            (r#""a\`b""#, &[r"a\`b"]),
            ("\"a\\\nb\"", &["a\\\nb"]),
            (r#""a\"b""#, &[r#"a"b"#]),
            (r#""a\\b""#, &[r"a\b"]),
            (r"a\ b \' \#", &["a b", "'", "#"]),
            ("a\\\nb", &["a\nb"]),
        ];

        for (command, words) in cases {
            let words: Vec<String> = words.iter().map(|&word| word.to_owned()).collect();

            assert_eq!(joined(command), Some(words), "{command:?}");
        }
    }

    #[test]
    fn an_open_quote_and_a_final_backslash_are_no_words() {
        for command in ["'unbalanced", "a \"b", r"a\", r#""a\"#, r#""a\""#] {
            assert_eq!(split_words(command), None, "{command:?}");
        }
    }

    /// How a recording port ends every call.
    #[derive(Clone, Copy)]
    enum Ends {
        Printing(&'static str),
        TimingOut,
        KillingItself,
        Failing,
        Interrupted,
    }

    /// What a recording port was handed.
    #[derive(Debug, PartialEq)]
    struct Recorded {
        program: Program,
        args: Vec<String>,
        cwd: std::path::PathBuf,
        timeout: Option<Duration>,
        env: Vec<(String, String)>,
        remove: Vec<String>,
        stdin: Stdin,
        group: Group,
        /// The address of the interrupt state the call carries.
        interrupts: Option<usize>,
    }

    struct Recording<'a> {
        terminal: bool,
        ends: Ends,
        interrupts: &'a Interrupts,
        calls: Mutex<Vec<Recorded>>,
    }

    impl<'a> Recording<'a> {
        fn new(terminal: bool, ends: Ends, interrupts: &'a Interrupts) -> Self {
            Self {
                terminal,
                ends,
                interrupts,
                calls: Mutex::default(),
            }
        }

        fn calls(&self) -> std::sync::MutexGuard<'_, Vec<Recorded>> {
            self.calls.lock().expect("the calls")
        }
    }

    impl RunPrograms for Recording<'_> {
        fn has_controlling_terminal(&self) -> bool {
            self.terminal
        }

        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let text = |word: &OsStr| word.to_str().expect("text").to_owned();
            self.calls().push(Recorded {
                program: call.program,
                args: call.args.iter().map(|arg| text(arg)).collect(),
                cwd: call.cwd.to_owned(),
                timeout: call.timeout,
                env: call
                    .env
                    .iter()
                    .map(|(name, value)| (text(name), text(value)))
                    .collect(),
                remove: call.remove.iter().map(|name| text(name)).collect(),
                stdin: call.stdin,
                group: call.group,
                interrupts: call.interrupts.map(|held| std::ptr::from_ref(held).addr()),
            });
            let finished = |exit, stdout: &str, stderr: &str| {
                Ok(Finished {
                    exit,
                    stdout: stdout.into(),
                    stderr: stderr.into(),
                })
            };
            match self.ends {
                Ends::Printing(stdout) => finished(Exit::Code(0), stdout, "a warning"),
                Ends::TimingOut => {
                    let timeout = call.timeout.expect("a timeout");
                    finished(Exit::Signal(9), "", &timeout_line(call, timeout))
                }
                Ends::KillingItself => finished(Exit::Signal(9), "", " killed \n"),
                Ends::Failing => Err(io::Error::from_raw_os_error(2)),
                Ends::Interrupted => {
                    self.interrupts.note();
                    finished(Exit::Code(0), "late", "")
                }
            }
        }
    }

    fn command(command: &str, shell: bool) -> EnvCommand {
        EnvCommand {
            command: command.to_owned(),
            format: EnvFormat::Raw,
            shell,
            exports: None,
        }
    }

    fn run(
        port: &Recording<'_>,
        entry: &EnvCommand,
        visible: &[(String, String)],
    ) -> Result<Vec<(String, String)>, LookupError> {
        let request = LookupRequest {
            band: "env.feature.vars",
            key: "TOKEN",
            entry,
            visible,
        };
        run_lookup(port, port.interrupts, Path::new("/ws"), &request)
    }

    #[test]
    fn every_call_has_the_fixed_shape_and_the_group_the_terminal_decides() {
        let visible = pairs(&[("WINTER_ENV", "workspace"), ("A", "x y")]);

        for (terminal, group) in [(false, Group::Own), (true, Group::Shared)] {
            for shell in [false, true] {
                let interrupts = Interrupts::new();
                let port = Recording::new(terminal, Ends::Printing(" v\n"), &interrupts);
                let entry = command("printf '%s' \"${A}\"", shell);

                assert_eq!(run(&port, &entry, &visible), Ok(pairs(&[("TOKEN", "v")])));

                let (program, args): (_, &[&str]) = if shell {
                    (Program::Shell, &["printf '%s' \"x y\""])
                } else {
                    (Program::Argv, &["printf", "%s", "x y"])
                };
                assert_eq!(
                    *port.calls(),
                    [Recorded {
                        program,
                        args: args.iter().map(|&arg| arg.to_owned()).collect(),
                        cwd: "/ws".into(),
                        timeout: Some(Duration::from_secs(30)),
                        env: visible.clone(),
                        remove: MANAGED_NAMES.map(str::to_owned).to_vec(),
                        stdin: Stdin::Null,
                        group,
                        interrupts: Some(std::ptr::from_ref(&interrupts).addr()),
                    }],
                    "{terminal} {shell}"
                );
            }
        }
    }

    #[test]
    fn each_ending_of_the_call_is_its_failure_with_the_declared_command() {
        let visible = pairs(&[("A", "read")]);
        let cases = [
            (Ends::TimingOut, LookupFailure::Timeout),
            (
                Ends::KillingItself,
                LookupFailure::Exit {
                    exit: Exit::Signal(9),
                    stderr: "killed".to_owned(),
                },
            ),
            (
                Ends::Failing,
                LookupFailure::Start {
                    cause: "No such file or directory".to_owned(),
                },
            ),
            (Ends::Interrupted, LookupFailure::Interrupted),
        ];

        for terminal in [false, true] {
            for (ends, failure) in cases.clone() {
                let interrupts = Interrupts::new();
                let port = Recording::new(terminal, ends, &interrupts);

                let error = run(&port, &command("vault ${A}", false), &visible)
                    .expect_err("a failed lookup");

                assert_eq!(
                    error,
                    LookupError {
                        band: "env.feature.vars".to_owned(),
                        key: "TOKEN".to_owned(),
                        command: "vault ${A}".into(),
                        cwd: Path::new("/ws").into(),
                        failure,
                    }
                );
            }
        }
    }

    #[test]
    fn a_call_the_port_ends_as_its_timeout_shows_exit_minus_9_and_no_stderr() {
        let interrupts = Interrupts::new();
        let port = Recording::new(false, Ends::TimingOut, &interrupts);

        let error = run(&port, &command("vault read", false), &[]).expect_err("a timeout");

        assert_eq!(
            error.detailed(),
            "env.feature.vars key 'TOKEN': command `vault read` timed out after 30s\
             \n  cwd: /ws\n  exit -9 (killed by signal 9)"
        );
    }

    #[test]
    fn a_command_that_forms_no_words_starts_nothing() {
        let cases = [
            ("'unbalanced", LookupFailure::Tokenize),
            // A declared reference that nothing is visible under breaks the precondition.
            ("echo ${GONE}", LookupFailure::Tokenize),
            ("", LookupFailure::Empty),
            ("  \n ", LookupFailure::Empty),
        ];

        for (declared, failure) in cases {
            let interrupts = Interrupts::new();
            let port = Recording::new(false, Ends::Printing(""), &interrupts);

            let error = run(&port, &command(declared, false), &[]).expect_err("no words");

            assert_eq!(error.failure, failure, "{declared:?}");
            assert!(port.calls().is_empty(), "{declared:?}");
        }
    }

    #[test]
    fn only_a_reference_the_declared_command_holds_is_rendered() {
        let visible = pairs(&[("A", "v")]);
        let cases = [
            // Assembled by the split, from one piece or another of quoting.
            ("'$'{A}", "${A}"),
            (r#""$"{A}"#, "${A}"),
            ("${A''}", "${A}"),
            (r"$\{A}", "${A}"),
            ("$''{GONE}", "${GONE}"),
            // Declared, whatever stands around it.
            ("${A}", "v"),
            ("'${A}'", "v"),
            (r"\${A}", "v"),
            (r#""\${A}""#, r"\v"),
            (r#"a''${A}"b""#, "avb"),
            (r#""\\${A}""#, r"\v"),
        ];

        for (word, argument) in cases {
            let interrupts = Interrupts::new();
            let port = Recording::new(false, Ends::Printing(""), &interrupts);

            run(&port, &command(&format!("echo {word}"), false), &visible).expect("a lookup");

            assert_eq!(port.calls()[0].args, ["echo", argument], "{word}");
        }
    }

    /// The names of the operation spans opened.
    #[derive(Default)]
    struct Spans(Mutex<Vec<&'static str>>);

    struct Open;

    impl OperationSpan for Open {
        fn failed(&mut self, _: &'static str) {}
    }

    impl CommandTracer for Spans {
        fn command_started(&self, _: &[String], _: TraceLog) {}

        fn operation(
            &self,
            name: &'static str,
            _: &[(&'static str, &str)],
        ) -> Box<dyn OperationSpan + '_> {
            self.0.lock().expect("the spans").push(name);
            Box::new(Open)
        }
    }

    /// The signature is what guarantees this: a lookup is handed no tracer and no log, so it has nothing to open
    /// a span or write a record with. What it could leak through is the overlay of the call and its error.
    #[test]
    fn a_lookup_opens_no_span_and_its_error_holds_no_value_or_output() {
        let tracer = Spans::default();
        let interrupts = Interrupts::new();
        let port = Recording::new(false, Ends::Printing("[\"printed-secret\"]"), &interrupts);
        let visible = pairs(&[("A", "visible-secret")]);
        let entry = EnvCommand {
            format: EnvFormat::Json,
            ..command("vault ${A}", false)
        };

        let error = run(&port, &entry, &visible).expect_err("not an object");

        assert!(tracer.0.lock().expect("the spans").is_empty());
        assert_eq!(port.calls()[0].env, visible);
        for text in [error.to_string(), error.detailed(), format!("{error:?}")] {
            assert!(!text.contains("secret"), "{text}");
        }
    }
}
