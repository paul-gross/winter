//! The scaffold that runs the library in process: the one place a component test builds an `Invocation`.
//!
//! A component test file declares it with `#[path = "support/in_process.rs"] mod in_process;`. Cargo builds no
//! test target from this file, because it lies in a subdirectory of `tests/` that holds no `main.rs`.

#![allow(dead_code, reason = "each test target uses part of the scaffold")]

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::Value;
use winter_workspace_core::{
    CommandTracer, HoldPanics, Homes, Identity, Interrupts, Invocation, ProcessEnv, Termination,
    TraceLog, run,
};
use winter_workspace_test_support::{PinnedEnv, TempTree};

/// No in-process invocation opens a terminal.
pub struct NoTerminal;

impl winter_workspace_core::OpenTerminal for NoTerminal {
    fn open(
        &self,
    ) -> Result<Box<dyn winter_workspace_core::Terminal + '_>, winter_workspace_core::OpenError>
    {
        Err(winter_workspace_core::OpenError::NoTerminal)
    }
}

/// What a command asked of the panic hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanicHoldCall {
    Hold,
    Release,
}

/// The panic hold of the scaffold. No hook of the binary runs in process, so there is no report to keep: it keeps
/// the calls, in order.
#[derive(Default)]
struct RecordingHold {
    calls: Mutex<Vec<PanicHoldCall>>,
}

impl HoldPanics for RecordingHold {
    fn hold(&self) {
        self.calls
            .lock()
            .expect("panic hold calls")
            .push(PanicHoldCall::Hold);
    }

    fn release(&self) {
        self.calls
            .lock()
            .expect("panic hold calls")
            .push(PanicHoldCall::Release);
    }
}

/// No in-process invocation makes a network request unless it supplies a scripted port.
pub struct RefusingHttp;

impl winter_workspace_core::HttpGet for RefusingHttp {
    fn get(
        &self,
        _: &str,
        _: std::time::Duration,
        _: &winter_workspace_core::Proxies,
    ) -> Result<u16, winter_workspace_core::HttpError> {
        Err(winter_workspace_core::HttpError::Connect(
            "HTTP is not scripted".into(),
        ))
    }
}

/// One invocation of the library, over handles the scaffold owns.
pub struct InProcess {
    args: Vec<OsString>,
    cwd: io::Result<PathBuf>,
    env: Vec<(OsString, OsString)>,
    stdin: Vec<u8>,
    stdout_is_terminal: bool,
    stderr_is_terminal: bool,
    has_controlling_terminal: bool,
    interrupts: Interrupts,
    homes: Homes,
}

/// No user is known: the default of an invocation, so no test reads the host's password database.
fn no_user(_: &str) -> Option<PathBuf> {
    None
}

impl InProcess {
    /// An invocation of `args` in the directory `/`, with an empty environment, an empty stdin, neither
    /// output stream a terminal, no interrupt pending, and no home directory known.
    pub fn new(args: &[&str]) -> Self {
        Self {
            args: args.iter().map(OsString::from).collect(),
            cwd: Ok(PathBuf::from("/")),
            env: Vec::new(),
            stdin: Vec::new(),
            stdout_is_terminal: false,
            stderr_is_terminal: false,
            has_controlling_terminal: false,
            interrupts: Interrupts::new(),
            homes: Homes {
                own: None,
                user: no_user,
            },
        }
    }

    /// An invocation of `args` in the workspace directory of `tree`, under the whole pinned environment.
    pub fn in_tree(tree: &TempTree, args: &[&str]) -> Self {
        Self::new(args)
            .cwd(&tree.workspace_dir())
            .pinned(&tree.env())
    }

    /// The same invocation for arguments that need not be text.
    pub fn os_args(args: Vec<OsString>) -> Self {
        Self {
            args,
            ..Self::new(&[])
        }
    }

    /// Sets the working directory.
    pub fn cwd(mut self, cwd: &Path) -> Self {
        self.cwd = Ok(cwd.to_path_buf());
        self
    }

    /// Makes the working directory one the process could not read: the invocation carries `error` in its
    /// place.
    pub fn cwd_error(mut self, error: io::Error) -> Self {
        self.cwd = Err(error);
        self
    }

    /// Adds one variable to the environment; a later value replaces an earlier one of the same key.
    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.env.push((OsString::from(key), OsString::from(value)));
        self
    }

    /// Makes the environment the whole of `pinned`, the pinned environment of a tree, in place of what was
    /// set before. An invocation that starts a program takes this: the program is then found on the pinned
    /// `PATH` and gets nothing but the pinned variables and those added after this call.
    pub fn pinned(mut self, pinned: &PinnedEnv) -> Self {
        self.env = pinned
            .variables()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        self
    }

    /// Sets the bytes stdin holds.
    pub fn stdin(mut self, bytes: &[u8]) -> Self {
        self.stdin = bytes.to_vec();
        self
    }

    /// Makes an interrupt pending: the invocation runs as one whose command deferred the interrupt and whose
    /// handler then noted one.
    pub fn interrupt_pending(self) -> Self {
        self.interrupts.defer();
        self.interrupts.note();
        self
    }

    /// Sets the home directories a leading `~` names: `own` for the invoking user, `user` for a named one.
    pub fn homes(mut self, own: Option<&Path>, user: fn(&str) -> Option<PathBuf>) -> Self {
        self.homes = Homes {
            own: own.map(Path::to_path_buf),
            user,
        };
        self
    }

    /// Makes the invocation one of a process that has a controlling terminal.
    pub fn controlling_terminal(mut self) -> Self {
        self.has_controlling_terminal = true;
        self
    }

    /// Runs the invocation with an in-memory stdout and stderr, and returns both as text.
    pub fn run(self) -> Ended {
        let mut stdout = Vec::new();
        let ended = self.run_with_stdout(&mut stdout);
        Ended {
            stdout: String::from_utf8(stdout).expect("UTF-8 on stdout"),
            ..ended
        }
    }

    /// Runs the invocation with `stdout` as its stdout, an in-memory stderr, and a tracer that records what
    /// the library announces to it.
    ///
    /// The scaffold cannot read back what a handle of the test's own was given, so `stdout` of the returned
    /// value is empty.
    pub fn run_with_stdout(self, stdout: &mut dyn Write) -> Ended {
        let mut stdin: &[u8] = &self.stdin;
        let mut stderr = Vec::new();
        let tracer = Recording::default();
        let panics = RecordingHold::default();
        let termination = run(Invocation {
            args: self.args,
            cwd: self.cwd,
            env: ProcessEnv::from_vars(self.env),
            identity: Identity {
                program: "winter-workspace",
                version: "0.1.0",
            },
            executable: PathBuf::from("/opt/winter/bin/winter-workspace"),
            stdin: &mut stdin,
            inherit_stdin: false,
            stdout,
            stderr: &mut stderr,
            stdout_is_terminal: self.stdout_is_terminal,
            stderr_is_terminal: self.stderr_is_terminal,
            has_controlling_terminal: self.has_controlling_terminal,
            interrupts: &self.interrupts,
            tracer: &tracer,
            http: &RefusingHttp,
            terminal: &NoTerminal,
            panics: &panics,
            local_offset: time::UtcOffset::UTC,
            homes: self.homes,
        });
        Ended {
            termination,
            stdout: String::new(),
            stderr: String::from_utf8(stderr).expect("UTF-8 on stderr"),
            announced: tracer.announced.into_inner().expect("the announcement"),
            command_attributes: tracer.attributes.into_inner().expect("command attributes"),
            panic_hold_calls: panics.calls.into_inner().expect("panic hold calls"),
        }
    }
}

/// What an invocation ended with: how the library says it ends, and what it wrote.
pub struct Ended {
    pub termination: Termination,
    pub stdout: String,
    pub stderr: String,
    /// The command path the library announced to the tracer of the invocation, or `None` when it announced
    /// none.
    pub announced: Option<Vec<String>>,
    /// Explicit attributes set on the command span, in call order.
    pub command_attributes: Vec<(&'static str, String)>,
    /// What the command asked of the panic hold, in call order.
    pub panic_hold_calls: Vec<PanicHoldCall>,
}

/// The assertions more than one component test file makes on an ending. Each panics with what it found, at
/// the line of the test that called it, and `subject` names the case in that message.
impl Ended {
    /// A success with nothing on stderr: asserts `Termination::Success` and an empty stderr, whatever stdout holds.
    #[track_caller]
    pub fn assert_success(&self, subject: &str) {
        assert!(
            matches!(self.termination, Termination::Success),
            "{subject}: {:?}",
            self.termination
        );
        assert_eq!(self.stderr, "", "{subject}: stderr");
    }

    /// A success, whatever it wrote: asserts `Termination::Success`.
    #[track_caller]
    pub fn assert_succeeded(&self, subject: &str) {
        assert!(
            matches!(self.termination, Termination::Success),
            "{subject}: {:?}: {} {}",
            self.termination,
            self.stdout,
            self.stderr
        );
    }

    /// A run whose written result carries a failure: asserts `Termination::Reported`, which exits 1.
    #[track_caller]
    pub fn assert_reported(&self, subject: &str) {
        assert!(
            matches!(self.termination, Termination::Reported),
            "{subject}: {:?}: {} {}",
            self.termination,
            self.stdout,
            self.stderr
        );
        assert_eq!(self.termination.exit_code(), 1, "{subject}: exit code");
    }

    /// A run refused with one diagnostic: asserts `Termination::Reported`, which exits 1, an empty stdout, and
    /// one line on stderr that starts with `error: `.
    #[track_caller]
    pub fn assert_refused(&self, subject: &str) {
        self.assert_reported(subject);
        assert_eq!(self.stdout, "", "{subject}: stdout");
        assert_eq!(self.stderr.lines().count(), 1, "{subject}: {}", self.stderr);
        assert!(
            self.stderr.starts_with("error: "),
            "{subject}: {}",
            self.stderr
        );
    }

    /// A success that wrote one JSON document and nothing else: asserts `Termination::Success` and an empty
    /// stderr, and answers stdout parsed as JSON.
    #[track_caller]
    pub fn document(&self, subject: &str) -> Value {
        assert!(
            matches!(self.termination, Termination::Success),
            "{subject}: {:?}",
            self.termination
        );
        assert_eq!(self.stderr, "", "{subject}: stderr");
        match serde_json::from_str(&self.stdout) {
            Ok(document) => document,
            Err(error) => panic!("{subject}: {error}: {:?}", self.stdout),
        }
    }

    /// A run of JSON events: asserts the exit code `exit_code`, an empty stderr, and a stdout of whole lines,
    /// and answers each line parsed as JSON.
    #[track_caller]
    pub fn events(&self, exit_code: u8, subject: &str) -> Vec<Value> {
        assert_eq!(
            self.termination.exit_code(),
            exit_code,
            "{subject}: {:?} {}",
            self.termination,
            self.stdout
        );
        assert_eq!(self.stderr, "", "{subject}: stderr");
        assert!(self.stdout.ends_with('\n'), "{subject}: {:?}", self.stdout);
        self.stdout
            .lines()
            .map(|line| match serde_json::from_str(line) {
                Ok(event) => event,
                Err(error) => panic!("{subject}: {error}: {line:?}"),
            })
            .collect()
    }

    /// An ending that wrote nothing: asserts an empty stdout, an empty stderr, and the exit code `exit_code`,
    /// and answers the termination, for the test to match its variant.
    #[track_caller]
    pub fn wrote_nothing(self, exit_code: u8, subject: &str) -> Termination {
        assert_eq!(self.stdout, "", "{subject}: stdout");
        assert_eq!(self.stderr, "", "{subject}: stderr");
        assert_eq!(
            self.termination.exit_code(),
            exit_code,
            "{subject}: exit code"
        );
        self.termination
    }
}

/// Each line of `text` parsed as JSON, for a stdout whose ending the test asserts on its own.
#[track_caller]
pub fn parsed(text: &str) -> Vec<Value> {
    text.lines()
        .map(|line| serde_json::from_str(line).expect("a line of JSON"))
        .collect()
}

/// The tracer of the scaffold: it keeps the command path it is told, and fails when it is told a second one.
#[derive(Default)]
struct Recording {
    announced: Mutex<Option<Vec<String>>>,
    attributes: Mutex<Vec<(&'static str, String)>>,
}

impl CommandTracer for Recording {
    fn set_command_attribute(&self, key: &'static str, value: &str) {
        assert!(self.announced.lock().expect("announcement").is_some());
        self.attributes
            .lock()
            .expect("attributes")
            .push((key, value.to_owned()));
    }

    fn command_started(&self, command_path: &[String], _: TraceLog) {
        let earlier = self
            .announced
            .lock()
            .expect("the announcement")
            .replace(command_path.to_vec());
        assert_eq!(earlier, None, "a command was announced twice");
    }
}
