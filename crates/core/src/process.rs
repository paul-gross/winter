//! The entry of the library: what the binary hands over, and `run`, which acts on what the parser answers.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::context::Context;
use crate::dashboard::terminal::OpenTerminal;
use crate::diagnostics::{self, Record};
use crate::files::{OsFiles, OsLogFiles, OsProviderHost};
use crate::logging::Level;
use crate::output;
use crate::parse::{self, Outcome, Parsed, Stage};
use crate::programs::OsPrograms;
use crate::registry::{Entry, REGISTRY};
use crate::services::host::HttpGet;
use crate::termination::{InternalError, Termination};
use crate::trace::{CommandTracer, TraceLog};

/// The name and version the binary reports.
pub struct Identity {
    /// The program name; never derived from the first process argument.
    pub program: &'static str,
    /// The version of the binary package.
    pub version: &'static str,
}

/// The home directories a leading `~` names. The library reads no environment or password database: the binary
/// builds this once and a test builds its own.
pub struct Homes {
    /// The home of the invoking user, or `None` when it has none.
    pub own: Option<PathBuf>,
    /// The home of the named user, or `None` when the name is unknown.
    pub user: fn(&str) -> Option<PathBuf>,
}

/// A snapshot of the process environment, taken once by the binary.
pub struct ProcessEnv(HashMap<OsString, OsString>);

impl ProcessEnv {
    /// Builds the snapshot from name and value pairs; a later pair replaces an earlier one of the same name.
    pub fn from_vars(vars: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
        Self(vars.into_iter().collect())
    }

    /// The value of `key`, or `None` when the snapshot does not hold it.
    pub fn get(&self, key: &str) -> Option<&OsStr> {
        self.0.get(OsStr::new(key)).map(OsString::as_os_str)
    }

    /// Every name the snapshot holds, in no particular order.
    pub fn names(&self) -> impl Iterator<Item = &OsStr> {
        self.0.keys().map(OsString::as_os_str)
    }

    /// Every name the snapshot holds with its value, bytes as given, in no particular order.
    pub fn pairs(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
    }
}

/// Everything one invocation is given by the process that hosts it.
pub struct Invocation<'a> {
    /// The process arguments without the program name.
    pub args: Vec<OsString>,
    /// The working directory, or the error the process met when it asked for it. The error is kept as it
    /// is: only a command that is dispatched reads the directory, and such a command ends with that error.
    pub cwd: io::Result<PathBuf>,
    pub env: ProcessEnv,
    pub identity: Identity,
    /// The path of the running executable, which the OS provider host answers and a tmux launch line names.
    pub executable: PathBuf,
    pub stdin: &'a mut dyn BufRead,
    /// Whether children may inherit the host's stdin descriptor, independently of this buffered reader.
    pub inherit_stdin: bool,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
    pub stdout_is_terminal: bool,
    pub stderr_is_terminal: bool,
    /// Whether the process has a controlling terminal, which the program port answers a caller.
    pub has_controlling_terminal: bool,
    /// The interrupt state of the process, shared with the handler the host installed.
    pub interrupts: &'a Interrupts,
    /// The tracer of the host, which is told once which command the invocation runs.
    pub tracer: &'a dyn CommandTracer,
    /// The host's HTTP adapter, borrowed by the invocation's provider host.
    pub http: &'a dyn HttpGet,
    /// The host's terminal adapter, which a command opens when it draws full screen.
    pub terminal: &'a dyn OpenTerminal,
    /// The host's hold on panic reports, which a command takes while it draws full screen.
    pub panics: &'a dyn HoldPanics,
    /// The home directories a leading `~` names, which the binary built once.
    pub homes: Homes,
    /// The local UTC offset the binary read while the process had one thread; UTC where it could not.
    pub local_offset: time::UtcOffset,
}

/// The host's hold on the reports of panics, so that none is written over a full screen.
pub trait HoldPanics: Sync {
    /// From now until [`HoldPanics::release`], the host writes no report of a panic on a thread whose panic it
    /// does not answer itself: it keeps each report, in the order raised.
    fn hold(&self);

    /// Writes each kept report to the error stream of the process, in order, and ends the hold.
    fn release(&self);
}

/// An in-memory invocation has no panic hook of its own, so there is nothing to hold.
#[cfg(test)]
pub(crate) struct NoHold;

#[cfg(test)]
impl HoldPanics for NoHold {
    fn hold(&self) {}

    fn release(&self) {}
}

/// Whether a command has taken the interrupt over, and whether an interrupt arrived.
///
/// A process holds one value, which its interrupt handler and the library share. The handler calls
/// [`Interrupts::note`] for every interrupt, before anything else. Until a command defers, the handler then ends
/// the process itself. While one defers, the handler returns, and the command, once it has called
/// [`Interrupts::release`], reads [`Interrupts::pending`] and ends the invocation when that is true. A program-port
/// call that is given the value defers and releases around its child on the command's behalf; the command still reads
/// [`Interrupts::pending`] after the call.
///
/// Every method is lock-free: it takes no lock and waits for nothing, so each may be called from a signal
/// handler.
#[derive(Debug)]
pub struct Interrupts {
    /// How many calls of `defer` no `release` has answered yet.
    deferred: AtomicUsize,
    pending: AtomicBool,
}

impl Interrupts {
    /// A value that is not deferred and has no interrupt pending.
    pub const fn new() -> Self {
        Self {
            deferred: AtomicUsize::new(0),
            pending: AtomicBool::new(false),
        }
    }

    /// Whether a command holds the interrupt: some `defer` is not yet answered by a `release`.
    pub fn is_deferred(&self) -> bool {
        self.deferred.load(Ordering::SeqCst) > 0
    }

    /// Records that an interrupt arrived. The handler calls it for every interrupt, before it tests whether a
    /// command defers: with the test first, an interrupt that lands on another thread could be noted only after
    /// the command had released and read [`Interrupts::pending`], and would be lost.
    pub fn note(&self) {
        self.pending.store(true, Ordering::SeqCst);
    }

    /// Whether an interrupt was noted. Nothing clears it within an invocation: a `release` does not.
    ///
    /// A command that deferred reads it after its [`Interrupts::release`]: an interrupt that arrives after an
    /// earlier reading and before the release would end nothing. When it is true the command ends the invocation:
    /// a pending interrupt always does. A command whose loop outlives every child may also read it while it
    /// defers, to end that loop, as long as it reads it again after its release.
    pub fn pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    /// Takes the interrupt over, until the matching [`Interrupts::release`]. Calls nest.
    pub fn defer(&self) {
        self.deferred.fetch_add(1, Ordering::SeqCst);
    }

    /// Answers one `defer`. The interrupt is back with the handler once every `defer` is answered; a call
    /// that answers none changes nothing. The command that deferred then reads [`Interrupts::pending`].
    pub fn release(&self) {
        // An `Err` is the count already at zero, which stays.
        let _ = self
            .deferred
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |held| {
                held.checked_sub(1)
            });
    }
}

impl Default for Interrupts {
    fn default() -> Self {
        Self::new()
    }
}

/// Parses, dispatches, and returns how the invocation ends.
///
/// Writes results, and the help or version line a flag asks for, to the handles of `invocation`. Never writes
/// the final diagnostic and never exits: the caller renders the returned [`Termination`] and maps its exit
/// code.
pub fn run(invocation: Invocation<'_>) -> Termination {
    run_with(REGISTRY, invocation)
}

/// A command was selected though no command name was resolved.
#[derive(Debug, thiserror::Error)]
#[error("the parser selected a command under an empty command path")]
struct DispatchAtRoot;

/// [`run`] over the commands of `entries`: asks the parser, then acts on its answer.
///
/// The one place that writes the help and the version line, builds the `Context`, with the programs of the
/// operating system built once from the environment snapshot and the invocation, and calls a command. Once a
/// command name was resolved it writes one debug record that names the command path to the stderr handle and
/// then announces that path to the tracer of the invocation, once and whatever the outcome. The working
/// directory is read only for a command that is dispatched: when the invocation carries an error in its place,
/// that command is not called and the invocation ends as an internal failure with the error as its source.
pub(crate) fn run_with(entries: &[Entry], invocation: Invocation<'_>) -> Termination {
    let Invocation {
        args,
        cwd,
        env,
        identity,
        executable,
        stdin,
        inherit_stdin,
        stdout,
        stderr,
        stdout_is_terminal,
        stderr_is_terminal,
        has_controlling_terminal,
        interrupts,
        tracer,
        http,
        terminal,
        panics,
        homes,
        local_offset,
    } = invocation;

    let Parsed { stage, outcome } = parse::parse(entries, &identity, &args);
    // Logging and the root option values are resolved only once a command name was: an invocation that ends
    // at the root resolves neither and writes no record.
    let command = match stage {
        Stage::Root => None,
        Stage::Command { invoked, root } => {
            let (options, log) = parse::root_values(&root, &env);
            diagnostics::record(
                stderr,
                log,
                &Record {
                    level: Level::Debug,
                    origin: "parse",
                    message: &format!("command path: {}", invoked.path.join(" ")),
                    only_when_switched: false,
                },
            );
            tracer.command_started(&invoked.path, TraceLog::new(log));
            Some((invoked, options, log))
        }
    };
    match outcome {
        Outcome::Help(text) => output::text(stdout, &text),
        Outcome::Version(line) => output::line(stdout, &line),
        Outcome::Ended(ending) => ending,
        Outcome::Dispatch { run, matches } => {
            let Some((invoked, options, log)) = command else {
                return Termination::Internal(Box::new(InternalError::unexpected(DispatchAtRoot)));
            };
            let cwd = match cwd {
                Ok(cwd) => cwd,
                Err(error) => {
                    return Termination::Internal(Box::new(InternalError::unexpected(error)));
                }
            };
            let programs = OsPrograms::new(&env, inherit_stdin)
                .with_controlling_terminal(has_controlling_terminal);
            let host = OsProviderHost::new(cwd.clone(), executable, http);
            let mut cx = Context {
                cwd: &cwd,
                env: &env,
                identity: &identity,
                stdin,
                out: stdout,
                err: stderr,
                out_is_terminal: stdout_is_terminal,
                err_is_terminal: stderr_is_terminal,
                files: &OsFiles,
                file_writer: &OsFiles,
                scratch: &OsFiles,
                log_files: &OsLogFiles,
                programs: &programs,
                host: &host,
                tracer,
                terminal,
                panics,
                invoked: &invoked,
                root: &options,
                log,
                interrupts,
                homes: &homes,
                local_offset,
            };
            run(&matches, &mut cx)
        }
    }
}

/// Runs `args` over the commands of `entries` with in-memory handles, and returns the ending with what was
/// written to stdout and to stderr.
///
/// The working directory is `/`, the environment and stdin are empty, neither stream is a terminal, and the
/// interrupt state is one of the run's own. The tracer does nothing and the HTTP port refuses without
/// opening a socket.
#[cfg(test)]
pub(crate) fn run_in_memory(entries: &[Entry], args: &[&str]) -> (Termination, String, String) {
    let mut stdin: &[u8] = &[];
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let interrupts = Interrupts::new();
    let termination = run_with(
        entries,
        Invocation {
            args: args.iter().map(OsString::from).collect(),
            cwd: Ok(PathBuf::from("/")),
            env: ProcessEnv::from_vars([]),
            identity: Identity {
                program: "winter-workspace",
                version: "0.1.0",
            },
            executable: PathBuf::from("/opt/winter/bin/winter-workspace"),
            stdin: &mut stdin,
            inherit_stdin: false,
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdout_is_terminal: false,
            stderr_is_terminal: false,
            has_controlling_terminal: false,
            interrupts: &interrupts,
            tracer: &crate::trace::NoTrace,
            http: &crate::services::host::RefusingHttp,
            terminal: &crate::dashboard::terminal::NoTerminal,
            panics: &NoHold,
            local_offset: time::UtcOffset::UTC,
            homes: Homes {
                own: None,
                user: |_| None,
            },
        },
    );
    (
        termination,
        String::from_utf8(stdout).expect("UTF-8 on stdout"),
        String::from_utf8(stderr).expect("UTF-8 on stderr"),
    )
}

#[cfg(test)]
mod tests {
    use clap::ArgMatches;

    use super::*;
    use crate::registry::Registration;

    fn show_args(command: clap::Command) -> clap::Command {
        command.about("Show the node being run")
    }

    fn show_run(_: &ArgMatches, cx: &mut Context<'_>) -> Termination {
        output::line(
            cx.out,
            &format!(
                "{} | {} | {}",
                cx.invoked.path.join(" "),
                cx.invoked.usage.line,
                cx.invoked.usage.help_command
            ),
        )
    }

    static SHOW: Registration = Registration::Command {
        args: show_args,
        run: show_run,
        hidden: false,
    };
    static DISPLAY: Registration = Registration::Alias { of: "show" };

    fn given_args(command: clap::Command) -> clap::Command {
        command.about("Show the root option values and the logging")
    }

    fn given_run(_: &ArgMatches, cx: &mut Context<'_>) -> Termination {
        output::line(cx.out, &format!("{:?} | {:?}", cx.root, cx.log))
    }

    static GIVEN: Registration = Registration::Command {
        args: given_args,
        run: given_run,
        hidden: false,
    };

    static ENTRIES: &[Entry] = &[
        Entry {
            path: &["env", "display"],
            file: "crates/core/src/commands/env/display.rs",
            registration: &DISPLAY,
        },
        Entry {
            path: &["env", "given"],
            file: "crates/core/src/commands/env/given.rs",
            registration: &GIVEN,
        },
        Entry {
            path: &["env", "show"],
            file: "crates/core/src/commands/env/show.rs",
            registration: &SHOW,
        },
    ];

    #[test]
    fn a_fresh_interrupts_is_neither_deferred_nor_pending() {
        let interrupts = Interrupts::new();

        assert!(!interrupts.is_deferred());
        assert!(!interrupts.pending());
        assert!(!Interrupts::default().is_deferred());
        assert!(!Interrupts::default().pending());
    }

    #[test]
    fn an_interrupt_that_was_noted_is_pending() {
        let interrupts = Interrupts::new();

        interrupts.note();

        assert!(interrupts.pending());
        assert!(!interrupts.is_deferred());
    }

    #[test]
    fn defer_and_release_nest() {
        let interrupts = Interrupts::new();

        interrupts.defer();
        assert!(interrupts.is_deferred());
        interrupts.defer();
        interrupts.release();
        assert!(interrupts.is_deferred(), "one defer is not yet answered");
        interrupts.release();
        assert!(!interrupts.is_deferred());
        assert!(!interrupts.pending());
    }

    #[test]
    fn a_release_that_answers_no_defer_changes_nothing() {
        let interrupts = Interrupts::new();

        interrupts.release();
        assert!(!interrupts.is_deferred());
        interrupts.defer();
        assert!(interrupts.is_deferred(), "the release before left no debt");
    }

    #[test]
    fn a_release_leaves_a_noted_interrupt_pending() {
        let interrupts = Interrupts::new();

        interrupts.defer();
        interrupts.note();
        interrupts.release();

        assert!(interrupts.pending());
        assert!(!interrupts.is_deferred());
    }

    #[test]
    fn process_env_returns_the_value_of_a_present_key_only() {
        let env = ProcessEnv::from_vars([
            (OsString::from("HOME"), OsString::from("/home/someone")),
            (OsString::from("EDITOR"), OsString::from("vi")),
        ]);

        assert_eq!(env.get("EDITOR"), Some(OsStr::new("vi")));
        assert_eq!(env.get("SHELL"), None);
    }

    #[test]
    fn the_pairs_of_a_process_env_are_its_names_and_values_as_given_utf_8_or_not() {
        use std::os::unix::ffi::OsStrExt;

        let name = OsStr::from_bytes(b"NAME\xff");
        let value = OsStr::from_bytes(b"value\xfe");
        let env = ProcessEnv::from_vars([
            (name.to_owned(), value.to_owned()),
            (OsString::from("EDITOR"), OsString::from("vi")),
        ]);

        let mut pairs: Vec<(&OsStr, &OsStr)> = env.pairs().collect();
        pairs.sort();

        assert_eq!(
            pairs,
            [(OsStr::new("EDITOR"), OsStr::new("vi")), (name, value)]
        );
    }

    #[test]
    fn a_command_is_called_with_the_node_it_was_typed_as() {
        let (termination, stdout, stderr) = run_in_memory(ENTRIES, &["env", "show"]);

        assert!(matches!(termination, Termination::Success));
        assert_eq!(
            stdout,
            "env show | Usage: winter-workspace env show | winter-workspace env show --help\n"
        );
        assert_eq!(stderr, "");
    }

    #[test]
    fn an_alias_is_called_with_the_alias_name_in_its_path() {
        let (termination, stdout, _) = run_in_memory(ENTRIES, &["env", "display"]);

        assert!(matches!(termination, Termination::Success));
        assert!(stdout.starts_with("env display | "), "{stdout}");
        assert!(
            stdout.ends_with("| winter-workspace env display --help\n"),
            "{stdout}"
        );
    }

    #[test]
    fn a_command_is_called_with_the_root_option_values_and_the_logging() {
        let (termination, stdout, stderr) =
            run_in_memory(ENTRIES, &["-v", "--source-override", "T", "env", "given"]);

        assert!(matches!(termination, Termination::Success));
        assert_eq!(
            stdout,
            "RootOptions { source_override: Some(\"T\") } \
             | Log { threshold: Debug, switched: true }\n"
        );
        assert_eq!(stderr, "DEBUG parse: command path: env given\n");
    }

    #[test]
    fn a_command_typed_without_root_options_is_called_with_none_and_the_default_logging() {
        let (termination, stdout, stderr) = run_in_memory(ENTRIES, &["env", "given"]);

        assert!(matches!(termination, Termination::Success));
        assert_eq!(
            stdout,
            "RootOptions { source_override: None } \
             | Log { threshold: Warning, switched: false }\n"
        );
        assert_eq!(stderr, "");
    }

    fn terminal_args(command: clap::Command) -> clap::Command {
        command.about("Show what the programs answer for the controlling terminal")
    }

    fn terminal_run(_: &ArgMatches, cx: &mut Context<'_>) -> Termination {
        output::line(cx.out, &cx.programs.has_controlling_terminal().to_string())
    }

    static TERMINAL: Registration = Registration::Command {
        args: terminal_args,
        run: terminal_run,
        hidden: false,
    };

    fn http_run(_: &ArgMatches, cx: &mut Context<'_>) -> Termination {
        use crate::services::host::{HttpError, Proxies};
        let proxies = Proxies {
            by_scheme: vec![("https".into(), "http://proxy.invalid:8080".into())],
            no_proxy: Some("local.invalid".into()),
        };
        for (path, expected) in [
            ("ready", Ok(204)),
            ("unready", Ok(503)),
            ("timeout", Err(HttpError::Timeout)),
            ("tls", Err(HttpError::Tls("untrusted".into()))),
        ] {
            assert_eq!(
                cx.host.http_get(
                    &format!("https://fixture.invalid/{path}"),
                    std::time::Duration::from_millis(137),
                    &proxies,
                ),
                expected,
            );
        }
        Termination::Success
    }

    #[test]
    fn dispatched_commands_reach_the_invocations_http_port_through_the_os_host() {
        use crate::services::host::{HttpError, Proxies};
        use std::sync::Mutex;
        use std::time::Duration;

        #[derive(Default)]
        struct Http {
            calls: Mutex<Vec<(String, Duration, Proxies)>>,
        }
        impl HttpGet for Http {
            fn get(
                &self,
                url: &str,
                timeout: Duration,
                proxies: &Proxies,
            ) -> Result<u16, HttpError> {
                self.calls
                    .lock()
                    .expect("calls")
                    .push((url.into(), timeout, proxies.clone()));
                match url.rsplit('/').next().expect("path") {
                    "ready" => Ok(204),
                    "unready" => Ok(503),
                    "timeout" => Err(HttpError::Timeout),
                    "tls" => Err(HttpError::Tls("untrusted".into())),
                    _ => panic!("unexpected URL"),
                }
            }
        }
        static HTTP: Registration = Registration::Command {
            args: show_args,
            run: http_run,
            hidden: false,
        };
        let entries = [Entry {
            path: &["http"],
            file: "crates/core/src/commands/http.rs",
            registration: &HTTP,
        }];
        let http = Http::default();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let termination = run_with(
            &entries,
            Invocation {
                args: vec!["http".into()],
                cwd: Ok(PathBuf::from("/")),
                env: ProcessEnv::from_vars([]),
                identity: Identity {
                    program: "winter-workspace",
                    version: "0.1.0",
                },
                executable: PathBuf::from("/opt/winter/bin/winter-workspace"),
                stdin: &mut &b""[..],
                inherit_stdin: false,
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdout_is_terminal: false,
                stderr_is_terminal: false,
                has_controlling_terminal: false,
                interrupts: &Interrupts::new(),
                tracer: &crate::trace::NoTrace,
                http: &http,
                terminal: &crate::dashboard::terminal::NoTerminal,
                panics: &NoHold,
                local_offset: time::UtcOffset::UTC,
                homes: Homes {
                    own: None,
                    user: |_| None,
                },
            },
        );
        assert!(matches!(termination, Termination::Success));
        assert!(stdout.is_empty());
        assert!(stderr.is_empty());
        let expected: Vec<_> = ["ready", "unready", "timeout", "tls"]
            .into_iter()
            .map(|path| {
                (
                    format!("https://fixture.invalid/{path}"),
                    Duration::from_millis(137),
                    Proxies {
                        by_scheme: vec![("https".into(), "http://proxy.invalid:8080".into())],
                        no_proxy: Some("local.invalid".into()),
                    },
                )
            })
            .collect();
        assert_eq!(*http.calls.lock().expect("calls"), expected);
    }

    #[test]
    fn dispatched_commands_reach_the_invocations_terminal_port() {
        use crate::dashboard::terminal::{OpenError, OpenTerminal, Terminal};
        use std::sync::atomic::AtomicUsize;

        #[derive(Default)]
        struct Opener {
            opened: AtomicUsize,
        }
        impl OpenTerminal for Opener {
            fn open(&self) -> Result<Box<dyn Terminal + '_>, OpenError> {
                self.opened.fetch_add(1, Ordering::SeqCst);
                Err(OpenError::NoTerminal)
            }
        }
        fn open_run(_: &ArgMatches, cx: &mut Context<'_>) -> Termination {
            assert!(matches!(cx.terminal.open(), Err(OpenError::NoTerminal)));
            Termination::Success
        }
        static OPEN: Registration = Registration::Command {
            args: show_args,
            run: open_run,
            hidden: false,
        };
        let entries = [Entry {
            path: &["open"],
            file: "crates/core/src/commands/open.rs",
            registration: &OPEN,
        }];
        let opener = Opener::default();
        let termination = run_with(
            &entries,
            Invocation {
                args: vec!["open".into()],
                cwd: Ok(PathBuf::from("/")),
                env: ProcessEnv::from_vars([]),
                identity: Identity {
                    program: "winter-workspace",
                    version: "0.1.0",
                },
                executable: PathBuf::from("/opt/winter/bin/winter-workspace"),
                stdin: &mut &b""[..],
                inherit_stdin: false,
                stdout: &mut Vec::new(),
                stderr: &mut Vec::new(),
                stdout_is_terminal: false,
                stderr_is_terminal: false,
                has_controlling_terminal: false,
                interrupts: &Interrupts::new(),
                tracer: &crate::trace::NoTrace,
                http: &crate::services::host::RefusingHttp,
                terminal: &opener,
                panics: &NoHold,
                local_offset: time::UtcOffset::UTC,
                homes: Homes {
                    own: None,
                    user: |_| None,
                },
            },
        );
        assert!(matches!(termination, Termination::Success));
        assert_eq!(opener.opened.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn dispatched_commands_reach_the_invocations_panic_hold() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct Holder {
            calls: Mutex<Vec<&'static str>>,
        }
        impl HoldPanics for Holder {
            fn hold(&self) {
                self.calls.lock().expect("calls").push("hold");
            }
            fn release(&self) {
                self.calls.lock().expect("calls").push("release");
            }
        }
        fn hold_run(_: &ArgMatches, cx: &mut Context<'_>) -> Termination {
            cx.panics.hold();
            cx.panics.release();
            Termination::Success
        }
        static HOLD: Registration = Registration::Command {
            args: show_args,
            run: hold_run,
            hidden: false,
        };
        let entries = [Entry {
            path: &["hold"],
            file: "crates/core/src/commands/hold.rs",
            registration: &HOLD,
        }];
        let holder = Holder::default();

        let termination = run_with(
            &entries,
            Invocation {
                args: vec!["hold".into()],
                cwd: Ok(PathBuf::from("/")),
                env: ProcessEnv::from_vars([]),
                identity: Identity {
                    program: "winter-workspace",
                    version: "0.1.0",
                },
                executable: PathBuf::from("/opt/winter/bin/winter-workspace"),
                stdin: &mut &b""[..],
                inherit_stdin: false,
                stdout: &mut Vec::new(),
                stderr: &mut Vec::new(),
                stdout_is_terminal: false,
                stderr_is_terminal: false,
                has_controlling_terminal: false,
                interrupts: &Interrupts::new(),
                tracer: &crate::trace::NoTrace,
                http: &crate::services::host::RefusingHttp,
                terminal: &crate::dashboard::terminal::NoTerminal,
                panics: &holder,
                local_offset: time::UtcOffset::UTC,
                homes: Homes {
                    own: None,
                    user: |_| None,
                },
            },
        );

        assert!(matches!(termination, Termination::Success));
        assert_eq!(*holder.calls.lock().expect("calls"), ["hold", "release"]);
    }

    #[test]
    fn dispatched_commands_read_the_invocations_executable_through_the_host() {
        fn executable_run(_: &ArgMatches, cx: &mut Context<'_>) -> Termination {
            output::line(cx.out, &cx.host.executable().display().to_string())
        }
        static EXECUTABLE: Registration = Registration::Command {
            args: show_args,
            run: executable_run,
            hidden: false,
        };
        let entries = [Entry {
            path: &["executable"],
            file: "crates/core/src/commands/executable.rs",
            registration: &EXECUTABLE,
        }];
        let mut stdout = Vec::new();

        let termination = run_with(
            &entries,
            Invocation {
                args: vec!["executable".into()],
                cwd: Ok(PathBuf::from("/")),
                env: ProcessEnv::from_vars([]),
                identity: Identity {
                    program: "winter-workspace",
                    version: "0.1.0",
                },
                executable: PathBuf::from("/opt/other/winter-workspace"),
                stdin: &mut &b""[..],
                inherit_stdin: false,
                stdout: &mut stdout,
                stderr: &mut Vec::new(),
                stdout_is_terminal: false,
                stderr_is_terminal: false,
                has_controlling_terminal: false,
                interrupts: &Interrupts::new(),
                tracer: &crate::trace::NoTrace,
                http: &crate::services::host::RefusingHttp,
                terminal: &crate::dashboard::terminal::NoTerminal,
                panics: &NoHold,
                local_offset: time::UtcOffset::UTC,
                homes: Homes {
                    own: None,
                    user: |_| None,
                },
            },
        );

        assert!(matches!(termination, Termination::Success));
        assert_eq!(stdout, b"/opt/other/winter-workspace\n");
    }

    #[test]
    fn the_programs_of_an_invocation_answer_its_controlling_terminal() {
        let entries = [Entry {
            path: &["terminal"],
            file: "crates/core/src/commands/terminal.rs",
            registration: &TERMINAL,
        }];
        for has_controlling_terminal in [true, false] {
            let mut stdin: &[u8] = &[];
            let mut stdout = Vec::new();
            let interrupts = Interrupts::new();

            let termination = run_with(
                &entries,
                Invocation {
                    args: vec![OsString::from("terminal")],
                    cwd: Ok(PathBuf::from("/")),
                    env: ProcessEnv::from_vars([]),
                    identity: Identity {
                        program: "winter-workspace",
                        version: "0.1.0",
                    },
                    executable: PathBuf::from("/opt/winter/bin/winter-workspace"),
                    stdin: &mut stdin,
                    inherit_stdin: false,
                    stdout: &mut stdout,
                    stderr: &mut Vec::new(),
                    stdout_is_terminal: false,
                    stderr_is_terminal: false,
                    has_controlling_terminal,
                    interrupts: &interrupts,
                    tracer: &crate::trace::NoTrace,
                    http: &crate::services::host::RefusingHttp,
                    terminal: &crate::dashboard::terminal::NoTerminal,
                    panics: &NoHold,
                    local_offset: time::UtcOffset::UTC,
                    homes: Homes {
                        own: None,
                        user: |_| None,
                    },
                },
            );

            assert!(matches!(termination, Termination::Success));
            assert_eq!(stdout, format!("{has_controlling_terminal}\n").into_bytes());
        }
    }

    #[test]
    fn help_and_the_version_line_are_written_to_stdout_and_succeed() {
        let (termination, stdout, stderr) = run_in_memory(ENTRIES, &["env", "show", "--help"]);
        assert!(matches!(termination, Termination::Success));
        assert!(stdout.contains("Show the node being run"), "{stdout}");
        assert_eq!(stderr, "");

        let (termination, stdout, stderr) = run_in_memory(ENTRIES, &["--version"]);
        assert!(matches!(termination, Termination::Success));
        assert_eq!(stdout, "winter-workspace 0.1.0\n");
        assert_eq!(stderr, "");
    }

    #[test]
    fn an_ending_of_the_parser_is_returned_and_nothing_is_written() {
        for args in [&["env", "nope"][..], &["env"], &[]] {
            let (termination, stdout, stderr) = run_in_memory(ENTRIES, args);

            assert_eq!(termination.exit_code(), 2, "{args:?}");
            assert_eq!(stdout, "", "{args:?}");
            assert_eq!(stderr, "", "{args:?}");
        }
    }
}
