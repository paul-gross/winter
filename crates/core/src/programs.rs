//! The program port: how the library starts a program and waits for it, and its one adapter over the operating
//! system.
//!
//! The only source of the library that starts a process. The environment of a child is built from the
//! environment snapshot of the invocation and never inherited from the process.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::ops::ControlFlow;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process, kill_process_group};

use crate::process::{Interrupts, ProcessEnv};
use crate::services::host::{Signal as HostSignal, SignalError};

/// The system half of the provider host; file and process-table reads stay in the file adapter.
pub(crate) struct ProviderSystem {
    origin: Instant,
}

impl ProviderSystem {
    pub(crate) fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }

    pub(crate) fn is_executable(&self, path: &Path) -> bool {
        rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
    }

    pub(crate) fn is_writable(&self, path: &Path) -> bool {
        rustix::fs::access(path, rustix::fs::Access::WRITE_OK).is_ok()
    }

    pub(crate) fn uid(&self) -> u32 {
        rustix::process::getuid().as_raw()
    }

    pub(crate) fn signal(&self, pid: u32, signal: HostSignal) -> Result<(), SignalError> {
        let pid = i32::try_from(pid)
            .ok()
            .filter(|pid| *pid > 0)
            .and_then(Pid::from_raw)
            .ok_or(SignalError::NoSuchProcess)?;
        let result = match signal {
            HostSignal::Probe => rustix::process::test_kill_process(pid),
            HostSignal::Term => kill_process(pid, Signal::TERM),
            HostSignal::Kill => kill_process(pid, Signal::KILL),
        };
        result.map_err(signal_error)
    }

    pub(crate) fn now(&self) -> time::OffsetDateTime {
        time::OffsetDateTime::now_utc()
    }

    pub(crate) fn monotonic(&self) -> Duration {
        self.origin.elapsed()
    }

    pub(crate) fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    pub(crate) fn os(&self) -> &'static str {
        std::env::consts::OS
    }
}

fn signal_error(error: Errno) -> SignalError {
    match error {
        Errno::SRCH => SignalError::NoSuchProcess,
        Errno::PERM => SignalError::NotPermitted,
        error => SignalError::Other(error.into()),
    }
}

/// A program the library starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    Git,
    /// `/bin/sh -c`, with the command line supplied as the first argument.
    Shell,
    /// This tool, `winter-workspace`, looked up in the `PATH` the child receives. A nested workspace is driven
    /// by it.
    Workspace,
    /// The program the first argument names, started with the others as its arguments and no shell in between.
    /// A word that holds `/` is that path, relative to the working directory of the call; any other is looked up
    /// in the `PATH` the child receives. The child is given the word as its own name.
    Argv,
}

impl Program {
    /// The name the program is looked up by. [`Program::Argv`] is looked up by the first argument of a call and
    /// has no name of its own: it answers `argv`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::Shell => "/bin/sh",
            Self::Workspace => "winter-workspace",
            Self::Argv => "argv",
        }
    }
}

/// The input a child receives. Inheritance also requires the invocation's permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stdin {
    Null,
    Inherit,
}

/// The process group a child is started in, which decides what is killed when it is not waited for to its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    /// The group of this process. A kill reaches the child and its direct children, as `ps` lists them.
    Inherit,
    /// A new group that the child leads. A kill reaches the whole group, and a signal the terminal sends to the
    /// group of this process does not reach the child.
    Own,
    /// The group of this process. A kill reaches the child alone, and none of its descendants.
    Shared,
}

/// One start of a program: its arguments, its working directory, how long it may run, the variables it is given
/// beyond the environment of the invocation, its process group, and whether an interrupt ends it. The first
/// argument of [`Program::Argv`] names the program; the arguments of every other [`Program`] are what that program
/// is given, the command line first for the shell.
#[derive(Debug, Clone, Copy)]
pub struct Call<'a> {
    pub program: Program,
    pub args: &'a [&'a OsStr],
    pub cwd: &'a Path,
    /// The time the program may run before it is killed; `None` waits for it however long it runs.
    pub timeout: Option<Duration>,
    /// Variables laid over the environment of the child for this call alone: a name the child already has takes
    /// the value given here.
    pub env: &'a [(&'a OsStr, &'a OsStr)],
    /// Names removed after program defaults and before the per-call overlay.
    pub remove: &'a [&'a OsStr],
    /// Inheritance requires the adapter's invocation-level permission as well.
    pub stdin: Stdin,
    /// The process group the child is started in, which decides what a kill reaches.
    pub group: Group,
    /// With a value, the call defers the interrupt from before the start until the child is reaped, and kills
    /// what [`Call::group`] says once one is pending. The caller then reads [`Interrupts::pending`]. Only with
    /// [`Group::Own`] or [`Group::Shared`].
    pub interrupts: Option<&'a Interrupts>,
}

/// What a program that ran to its end wrote, and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    pub exit: Exit,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// How a program ended: with an exit code, or by a signal of that number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

impl Exit {
    /// The exit as one number: the code, or minus the number of the signal.
    pub fn number(self) -> i32 {
        match self {
            Self::Code(code) => code,
            Self::Signal(signal) => -signal,
        }
    }
}

/// Why a call of [`RunPrograms::stream`] failed, by whether its child came to exist.
#[derive(Debug)]
pub enum StreamError {
    /// An error before a child exists: the program could not be started, the call is one a stream does not take, or
    /// the port does not stream.
    Start(io::Error),
    /// An error after the spawn: the child's output or its end could not be read.
    Read(io::Error),
}

impl StreamError {
    /// The error, whichever side of the spawn it fell on.
    pub fn into_io(self) -> io::Error {
        match self {
            Self::Start(error) | Self::Read(error) => error,
        }
    }
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Start(error) => write!(f, "the program could not be started: {error}"),
            Self::Read(error) => write!(f, "the program's output could not be read: {error}"),
        }
    }
}

impl std::error::Error for StreamError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Start(error) | Self::Read(error) => Some(error),
        }
    }
}

/// How a call of [`RunPrograms::stream_until`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// The child was not asked to end: it ended by itself, or the port killed it at the deadline of the call or for
    /// a pending interrupt, which is `Exit::Signal(9)`.
    Exit(Exit),
    /// The caller asked for the end, and the child was killed and reaped.
    Stopped,
}

/// How a remote call waits between two attempts and draws the jitter of the wait: the real sleep and the real
/// random draw, which a test replaces.
#[derive(Clone, Copy)]
pub struct Pacing {
    /// Waits for the duration.
    pub sleep: fn(Duration),
    /// A number drawn uniformly from `[-1, 1]`.
    pub draw: fn() -> f64,
}

impl Pacing {
    /// The sleep of the thread and the random draw of the `fastrand` generator.
    pub fn real() -> Self {
        Self {
            sleep: std::thread::sleep,
            draw: || fastrand::f64().mul_add(2.0, -1.0),
        }
    }
}

/// After the child writes the specified stdout suffix, obtain the final bytes to send.
pub type InputAck<'a> = (&'a [u8], &'a dyn Fn() -> &'static [u8]);

/// Starts programs.
pub trait RunPrograms: Sync {
    /// The sleep and the draw a retried call paces itself with.
    fn pacing(&self) -> Pacing {
        Pacing::real()
    }

    /// Whether the process has a controlling terminal, the fact a caller chooses the group of a call by.
    fn has_controlling_terminal(&self) -> bool {
        false
    }

    /// Starts the program of `call` and waits for it, until its timeout when it has one. Its stdin follows `call`,
    /// and its stdout and stderr are captured. A program that outlives its timeout is killed, as its
    /// [`Group`] says, and ends as `Exit::Signal(9)` with the timeout line as its stderr. A program an interrupt
    /// ends, under [`Call::interrupts`], ends as `Exit::Signal(9)` with what was captured of its streams. A
    /// stream is captured whole when the program ends by itself; after a kill, what a surviving descendant has
    /// yet to write is not waited for under [`Group::Own`] or [`Group::Shared`].
    ///
    /// An error when the program cannot be started or waited for, and one of kind `InvalidInput`, with nothing
    /// started, for [`Program::Argv`] without arguments and for [`Call::interrupts`] with [`Group::Inherit`].
    fn run(&self, call: &Call<'_>) -> io::Result<Finished>;

    /// A captured run with explicit bytes instead of the call's stdin choice. With an acknowledgment,
    /// input stays open after the first bytes until the child acknowledges them on stdout.
    fn run_input(&self, _: &Call<'_>, _: &[u8], _: Option<InputAck<'_>>) -> io::Result<Finished> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "program byte input",
        ))
    }

    /// Delivers merged stdout and stderr live as byte lines, without newline delimiters. A final
    /// unterminated line is delivered too; bytes are not decoded. Completion retains code or signal.
    /// Implementations without streaming return `Unsupported` without starting a program. A stream has only
    /// [`Group::Inherit`] and no [`Call::interrupts`]: any other call is [`StreamError::Start`] of kind
    /// `InvalidInput`, with nothing started. A failure to read after the spawn is [`StreamError::Read`], and the
    /// child is still killed with its direct children and reaped.
    fn stream(&self, _: &Call<'_>, _: &mut dyn FnMut(&[u8])) -> Result<Exit, StreamError> {
        Err(StreamError::Start(io::Error::new(
            io::ErrorKind::Unsupported,
            "streaming programs",
        )))
    }

    /// As [`RunPrograms::stream`], for a program that is followed until the caller asks for its end. `stop` is
    /// called after each line, and at most 100 ms apart while none arrives. Once it answers true, no further line
    /// is delivered, the child is killed as its [`Group`] says and reaped, and the call answers [`Ended::Stopped`].
    ///
    /// [`Call::group`] and [`Call::interrupts`] hold as for [`RunPrograms::run`]. A deadline or a pending
    /// interrupt delivers the unterminated line already read, kills the child the same way, and answers
    /// `Exit::Signal(9)`.
    ///
    /// An error only when the program cannot be started, which includes what `run` refuses as `InvalidInput`. A
    /// failure to watch a started child kills it and answers `Exit::Signal(9)`. Implementations without this
    /// return `Unsupported` without starting a program.
    fn stream_until(
        &self,
        _: &Call<'_>,
        _: &(dyn Fn() -> bool + Sync),
        _: &mut dyn FnMut(&[u8]),
    ) -> io::Result<Ended> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "streaming programs until asked to end",
        ))
    }
}

/// The variable of the snapshot that no child is given.
const LAUNCH_TIME: &str = "WINTER_LAUNCH_TIME";

/// The variable that names the command git reaches a remote over SSH with, and its value when the snapshot
/// does not hold the variable.
const SSH_COMMAND: &str = "GIT_SSH_COMMAND";
const SSH_COMMAND_DEFAULT: &str =
    "ssh -o ConnectTimeout=10 -o ServerAliveInterval=30 -o ServerAliveCountMax=3";

/// The variables that decide the language of what git writes, each set to `C` so that its output reads the
/// same on every host.
const MESSAGE_LOCALE: [&str; 2] = ["LANGUAGE", "LC_ALL"];

/// The directories searched when the snapshot holds no `PATH`.
const DEFAULT_PATH: &str = "/bin:/usr/bin";

/// The programs of the operating system.
pub struct OsPrograms {
    /// The whole environment of a child.
    environment: BTreeMap<OsString, OsString>,
    /// `PATH` as the snapshot holds it.
    path: Option<OsString>,
    inherit_stdin: bool,
    has_controlling_terminal: bool,
}

impl OsPrograms {
    /// The programs as an invocation with the environment `snapshot` starts them. Only the binary
    /// authorizes inherited process stdin; otherwise even `Stdin::Inherit` reads empty input.
    pub fn new(snapshot: &ProcessEnv, inherit_stdin: bool) -> Self {
        let environment = child_environment(snapshot.pairs());
        let path = environment.get(OsStr::new("PATH")).cloned();
        Self {
            environment,
            path,
            inherit_stdin,
            has_controlling_terminal: false,
        }
    }

    /// The same programs, which answer `has` for [`RunPrograms::has_controlling_terminal`].
    pub fn with_controlling_terminal(mut self, has: bool) -> Self {
        self.has_controlling_terminal = has;
        self
    }

    /// The file `call` starts, by `executable`. The shell is `/bin/sh`. Git is searched for in the `PATH` of the
    /// snapshot, and `winter-workspace` in the `PATH` the child receives: that of `call.env` when it sets one, its last
    /// when it sets several, else the snapshot's. The file of [`Program::Argv`] is its first argument: that path
    /// when it holds `/`, else the file of that name in the `PATH` of the composed environment of the child.
    fn locate(&self, call: &Call<'_>, executable: &dyn Fn(&Path) -> bool) -> io::Result<PathBuf> {
        let path = match call.program {
            Program::Shell => return Ok(PathBuf::from(call.program.name())),
            Program::Git => self.path.as_deref(),
            Program::Workspace => call
                .env
                .iter()
                .rfind(|(name, _)| *name == OsStr::new("PATH"))
                .map(|&(_, value)| value)
                .or(self.path.as_deref()),
            Program::Argv => return self.locate_argv(call, executable),
        };
        let name = call.program.name();
        find_program(name, path, call.cwd, executable).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no executable file named {name} in a directory of PATH"),
            )
        })
    }

    /// The error of a name that is not found is that of the operating system alone: it holds neither the word
    /// nor a path, since a word may hold a value that is not to be shown.
    fn locate_argv(
        &self,
        call: &Call<'_>,
        executable: &dyn Fn(&Path) -> bool,
    ) -> io::Result<PathBuf> {
        let Some(&word) = call.args.first() else {
            return Err(invalid("an argument vector names no program"));
        };
        if word.as_bytes().contains(&b'/') {
            return Ok(call.cwd.join(word));
        }
        let environment = self.composed(call);
        let path = environment.get(OsStr::new("PATH")).map(OsString::as_os_str);
        find_program(word, path, call.cwd, executable).ok_or_else(|| Errno::NOENT.into())
    }

    /// The whole environment the child of `call` receives: that of the invocation, with git's message locale
    /// forced for git, without the names `call` removes, and with its variables laid over.
    pub(crate) fn composed(&self, call: &Call<'_>) -> BTreeMap<OsString, OsString> {
        let mut environment = self.environment.clone();
        if call.program == Program::Git {
            for name in MESSAGE_LOCALE {
                environment.insert(name.into(), "C".into());
            }
        }
        for name in call.remove {
            environment.remove(*name);
        }
        for &(name, value) in call.env {
            environment.insert(name.to_owned(), value.to_owned());
        }
        environment
    }

    fn command(&self, call: &Call<'_>) -> io::Result<std::process::Command> {
        let mut command = std::process::Command::new(self.locate(call, &is_executable)?);
        let args = match (call.program, call.args) {
            (Program::Argv, [word, rest @ ..]) => {
                command.arg0(word);
                rest
            }
            (Program::Shell, args) => {
                command.arg("-c");
                args
            }
            (_, args) => args,
        };
        if call.group == Group::Own {
            command.process_group(0);
        }
        command
            .args(args)
            .current_dir(call.cwd)
            .env_clear()
            .envs(self.composed(call))
            .stdin(if self.inherit_stdin && call.stdin == Stdin::Inherit {
                Stdio::inherit()
            } else {
                Stdio::null()
            });
        Ok(command)
    }
}

/// The base environment of a child, from the names and values of the snapshot: each as given, without
/// [`LAUNCH_TIME`], with [`SSH_COMMAND`] added when the snapshot holds no such name, an empty value being
/// one. The command builder forces git's message locale to C; shell commands retain this snapshot's locale.
fn child_environment<'s>(
    snapshot: impl Iterator<Item = (&'s OsStr, &'s OsStr)>,
) -> BTreeMap<OsString, OsString> {
    let mut environment: BTreeMap<OsString, OsString> = snapshot
        .filter(|(name, _)| *name != OsStr::new(LAUNCH_TIME))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    environment
        .entry(SSH_COMMAND.into())
        .or_insert_with(|| SSH_COMMAND_DEFAULT.into());
    environment
}

impl OsPrograms {
    fn capture(
        &self,
        call: &Call<'_>,
        input: Option<(&[u8], Option<InputAck<'_>>)>,
    ) -> io::Result<Finished> {
        refuse_inherited_deferral(call)?;
        let name = call.program.name();
        let mut command = self.command(call)?;
        let input = if let Some((bytes, ack)) = input {
            let (reader, writer) = io::pipe()?;
            rustix::fs::fcntl_setfl(&writer, rustix::fs::OFlags::NONBLOCK)?;
            command.stdin(reader);
            Some(PipeInput { writer, bytes, ack })
        } else {
            None
        };
        // Released on every way out, after the child is reaped.
        let _deferral = call.interrupts.map(Deferral::of);
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let deadline = call.timeout.map(|timeout| Instant::now() + timeout);
        // Drop the extra read end owned by the command before polling for writes.
        drop(command);
        let mut pipes = Pipes::of(
            &mut child,
            input.filter(|input| !input.bytes.is_empty() || input.ack.is_some()),
        );
        let waited =
            pipes
                .wait_for_close(deadline, call.interrupts)
                .and_then(|waited| match waited {
                    Waited::Ended if deadline.is_some() || call.interrupts.is_some() => {
                        wait_for_exit(&mut child, deadline, call.interrupts)
                    }
                    waited => Ok(waited),
                });
        let waited = match waited {
            Ok(waited) => waited,
            Err(error) => {
                self.kill(&mut child, call);
                let _ = child.wait();
                return Err(error);
            }
        };
        if waited != Waited::Ended {
            pipes.input = None;
            self.kill(&mut child, call);
            match call.group {
                Group::Inherit => pipes.read_to_end(),
                // A descendant that survives the kill, outside the group or sharing that of this process, may
                // hold the pipes for as long as it lives: only what they hold now is taken.
                Group::Own | Group::Shared => pipes.read_ready(),
            }
            let _ = child.wait();
            let stderr = match (waited, call.timeout) {
                (Waited::Expired, Some(timeout)) => timeout_line(call, timeout).into_bytes(),
                _ => pipes.stderr,
            };
            return Ok(Finished {
                exit: Exit::Signal(9),
                stdout: pipes.stdout,
                stderr,
            });
        }
        let status = child.wait()?;
        let exit = exit_of(status).ok_or_else(|| {
            io::Error::other(format!(
                "{name} ended with neither an exit code nor a signal"
            ))
        })?;
        Ok(Finished {
            exit,
            stdout: pipes.stdout,
            stderr: pipes.stderr,
        })
    }
}

impl RunPrograms for OsPrograms {
    fn has_controlling_terminal(&self) -> bool {
        self.has_controlling_terminal
    }

    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        self.capture(call, None)
    }

    fn run_input(
        &self,
        call: &Call<'_>,
        bytes: &[u8],
        ack: Option<InputAck<'_>>,
    ) -> io::Result<Finished> {
        self.capture(call, Some((bytes, ack)))
    }

    fn stream(&self, call: &Call<'_>, line: &mut dyn FnMut(&[u8])) -> Result<Exit, StreamError> {
        if call.group != Group::Inherit || call.interrupts.is_some() {
            return Err(StreamError::Start(invalid(
                "a streamed call takes neither a group nor the interrupt",
            )));
        }
        let (mut reader, writer) = io::pipe().map_err(StreamError::Start)?;
        let mut child = self
            .command(call)
            .map_err(StreamError::Start)?
            .stdout(writer.try_clone().map_err(StreamError::Start)?)
            .stderr(writer)
            .spawn()
            .map_err(StreamError::Start)?;
        let deadline = call.timeout.map(|timeout| Instant::now() + timeout);
        let result = stream_lines(&mut reader, deadline, line).and_then(|expired| {
            match (expired, deadline) {
                (false, Some(deadline)) => wait_for_exit(&mut child, Some(deadline), None)
                    .map(|waited| waited == Waited::Expired),
                (expired, _) => Ok(expired),
            }
        });
        match result {
            Ok(false) => exit_of(child.wait().map_err(StreamError::Read)?).ok_or_else(|| {
                StreamError::Read(io::Error::other("program ended without a code or signal"))
            }),
            result => {
                self.kill_tree(&mut child, call.cwd);
                let _ = child.wait();
                result.map(|_| Exit::Signal(9)).map_err(StreamError::Read)
            }
        }
    }

    fn stream_until(
        &self,
        call: &Call<'_>,
        stop: &(dyn Fn() -> bool + Sync),
        line: &mut dyn FnMut(&[u8]),
    ) -> io::Result<Ended> {
        refuse_inherited_deferral(call)?;
        let (reader, writer) = io::pipe()?;
        // Released on every way out, after the child is reaped.
        let _deferral = call.interrupts.map(Deferral::of);
        // The command is a temporary: it is gone, and with it the writers of this process, before the first read.
        let mut child = self
            .command(call)?
            .stdout(writer.try_clone()?)
            .stderr(writer)
            .spawn()?;
        let deadline = call.timeout.map(|timeout| Instant::now() + timeout);
        let ended = match follow(reader, &mut child, deadline, call.interrupts, stop, line) {
            Followed::Reaped(exit) => return Ok(Ended::Exit(exit)),
            Followed::Stopped => Ended::Stopped,
            Followed::Cut => Ended::Exit(Exit::Signal(9)),
        };
        self.kill(&mut child, call);
        let _ = child.wait();
        Ok(ended)
    }
}

/// Refuses a call that defers the interrupt without a group that says what a pending one kills.
fn refuse_inherited_deferral(call: &Call<'_>) -> io::Result<()> {
    if call.interrupts.is_some() && call.group == Group::Inherit {
        return Err(invalid(
            "a call that defers the interrupt needs a group of its own or a shared one",
        ));
    }
    Ok(())
}

/// The exit a status holds: `None` when it holds neither a code nor a signal.
fn exit_of(status: ExitStatus) -> Option<Exit> {
    status
        .code()
        .map(Exit::Code)
        .or_else(|| status.signal().map(Exit::Signal))
}

/// The longest [`follow`] waits between two calls of `stop`: half the bound the port gives, so that the time the
/// rest of a turn takes stays inside it.
const STOP_POLL: Duration = Duration::from_millis(50);

/// Why [`follow`] returned.
enum Followed {
    /// The child ended by itself and is reaped.
    Reaped(Exit),
    /// `stop` answered true. The child is not reaped.
    Stopped,
    /// The deadline passed, an interrupt is pending, or the child cannot be watched. It is not reaped.
    Cut,
}

/// Hands each line of `reader` to `line` until its end, then waits for `child`, calling `stop` throughout.
fn follow(
    reader: io::PipeReader,
    child: &mut Child,
    deadline: Option<Instant>,
    interrupts: Option<&Interrupts>,
    stop: &(dyn Fn() -> bool + Sync),
    line: &mut dyn FnMut(&[u8]),
) -> Followed {
    let mut take = |bytes: &[u8]| {
        line(bytes);
        if stop() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    // `None` once the output has ended.
    let mut reader = Some(reader);
    let mut pending_line = Vec::new();
    loop {
        if stop() {
            return Followed::Stopped;
        }
        let remaining = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if pending(interrupts) || remaining.is_some_and(|remaining| remaining.is_zero()) {
            return match split_lines(&mut pending_line, true, &mut take) {
                ControlFlow::Break(()) => Followed::Stopped,
                ControlFlow::Continue(()) => Followed::Cut,
            };
        }
        let wait = remaining.map_or(STOP_POLL, |remaining| STOP_POLL.min(remaining));
        if let Some(open) = reader.as_mut() {
            let Ok(ended) = read_within(open, Some(wait), &mut pending_line) else {
                return Followed::Cut;
            };
            if split_lines(&mut pending_line, ended, &mut take).is_break() {
                return Followed::Stopped;
            }
            if ended {
                reader = None;
            }
        } else {
            match child.try_wait() {
                // The child is reaped here, so nothing of it may be killed any more.
                Ok(Some(status)) => {
                    return Followed::Reaped(exit_of(status).unwrap_or(Exit::Signal(9)));
                }
                Ok(None) => std::thread::sleep(EXIT_POLL.min(wait)),
                Err(_) => return Followed::Cut,
            }
        }
    }
}

fn stream_lines(
    reader: &mut io::PipeReader,
    deadline: Option<Instant>,
    line: &mut dyn FnMut(&[u8]),
) -> io::Result<bool> {
    let mut take = |bytes: &[u8]| {
        line(bytes);
        ControlFlow::Continue(())
    };
    let mut pending = Vec::new();
    loop {
        let remaining = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if remaining.is_some_and(|remaining| remaining.is_zero()) {
            // Nothing is left to stop: `take` never breaks.
            let _ = split_lines(&mut pending, true, &mut take);
            return Ok(true);
        }
        let ended = read_within(reader, remaining, &mut pending)?;
        let _ = split_lines(&mut pending, ended, &mut take);
        if ended {
            return Ok(false);
        }
    }
}

/// Hands `take` each line of `pending` that a newline ends, without it, and, once the output has `ended`, the
/// unterminated one too, until `take` breaks. What was handed leaves `pending`, unless `take` broke.
fn split_lines(
    pending: &mut Vec<u8>,
    ended: bool,
    take: &mut dyn FnMut(&[u8]) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut consumed = 0;
    for (index, byte) in pending.iter().enumerate() {
        if *byte == b'\n' {
            take(&pending[consumed..index])?;
            consumed = index + 1;
        }
    }
    pending.drain(..consumed);
    if ended && !pending.is_empty() {
        take(pending)?;
        pending.clear();
    }
    ControlFlow::Continue(())
}

/// Reads into `into` what `reader` has ready within `wait`, however long that takes when it is `None`: `true`
/// when the stream ended. A wait that passes, or is interrupted, reads nothing.
fn read_within(
    reader: &mut io::PipeReader,
    wait: Option<Duration>,
    into: &mut Vec<u8>,
) -> io::Result<bool> {
    let ready = {
        let timeout = wait.map(timespec);
        let mut fds = [PollFd::new(&*reader, PollFlags::IN)];
        match poll(&mut fds, timeout.as_ref()) {
            Ok(count) => count > 0,
            Err(Errno::INTR) => false,
            Err(error) => return Err(error.into()),
        }
    };
    if ready {
        read_some(Some(reader), into)
    } else {
        Ok(false)
    }
}

/// A call that was refused before anything was started.
fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

/// One `defer` of the interrupt, answered when the value is dropped.
struct Deferral<'a>(&'a Interrupts);

impl<'a> Deferral<'a> {
    fn of(interrupts: &'a Interrupts) -> Self {
        interrupts.defer();
        Self(interrupts)
    }
}

impl Drop for Deferral<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl OsPrograms {
    /// Sends SIGKILL to what the group of `call` says, for a child that is not yet reaped. A failed kill is
    /// ignored.
    fn kill(&self, child: &mut Child, call: &Call<'_>) {
        match call.group {
            Group::Inherit => self.kill_tree(child, call.cwd),
            Group::Own => {
                // The unreaped leader keeps the id of the group from being given to another.
                let _ = kill_process_group(Pid::from_child(child), Signal::KILL);
                // A leader that moved to another group is still killed, so that it can be reaped.
                let _ = child.kill();
            }
            Group::Shared => {
                let _ = child.kill();
            }
        }
    }

    /// Kills a program that outlived its timeout: the direct children of
    /// `child` are listed with `ps -A -o pid= -o ppid=`, then `child` is sent SIGKILL, then each of them. A missing
    /// `ps`, a failed listing, and a failed kill are ignored.
    fn kill_tree(&self, child: &mut Child, cwd: &Path) {
        let children = self.children_of(child.id(), cwd);
        let _ = child.kill();
        for pid in children {
            if let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
                let _ = kill_process(pid, Signal::KILL);
            }
        }
    }

    /// The ids of the direct children of the process `pid`, by `ps`, which runs with no timeout.
    fn children_of(&self, pid: u32, cwd: &Path) -> Vec<u32> {
        let Some(ps) = find_program("ps", self.path.as_deref(), cwd, &is_executable) else {
            return Vec::new();
        };
        let Ok(listing) = std::process::Command::new(ps)
            .args(["-A", "-o", "pid=", "-o", "ppid="])
            .current_dir(cwd)
            .env_clear()
            .envs(&self.environment)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return Vec::new();
        };
        children_in_listing(&String::from_utf8_lossy(&listing.stdout), pid)
    }
}

/// The pids whose parent is `parent` in a `ps -A -o pid= -o ppid=` listing. Blank and malformed lines are skipped.
fn children_in_listing(listing: &str, parent: u32) -> Vec<u32> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid: u32 = fields.next()?.parse().ok()?;
            let ppid: u32 = fields.next()?.parse().ok()?;
            (fields.next().is_none() && ppid == parent).then_some(pid)
        })
        .collect()
}

/// How long a wait for a child to end sleeps between two looks at it.
const EXIT_POLL: Duration = Duration::from_millis(10);

/// The longest a wait that watches for an interrupt goes between two looks for one, and the longest the read of
/// what the pipes of a killed group hold goes on.
const SLICE: Duration = Duration::from_millis(100);

/// How a wait for a child stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waited {
    /// What was waited for happened.
    Ended,
    /// The deadline passed first.
    Expired,
    /// An interrupt was pending first.
    Interrupted,
}

fn pending(interrupts: Option<&Interrupts>) -> bool {
    interrupts.is_some_and(Interrupts::pending)
}

fn timespec(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(duration.subsec_nanos()),
    }
}

/// The bytes read of a child's two streams so far, and the streams still open.
struct Pipes<'a> {
    input: Option<PipeInput<'a>>,
    out: Option<std::process::ChildStdout>,
    err: Option<std::process::ChildStderr>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

struct PipeInput<'a> {
    writer: io::PipeWriter,
    bytes: &'a [u8],
    ack: Option<InputAck<'a>>,
}

impl PipeInput<'_> {
    fn send(&mut self) -> io::Result<bool> {
        match self.writer.write(self.bytes) {
            Ok(count) => {
                self.bytes = &self.bytes[count..];
                Ok(false)
            }
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(true),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

impl<'a> Pipes<'a> {
    fn of(child: &mut Child, input: Option<PipeInput<'a>>) -> Self {
        Self {
            input,
            out: child.stdout.take(),
            err: child.stderr.take(),
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    }

    fn is_open(&self) -> bool {
        self.out.is_some() || self.err.is_some() || self.input.is_some()
    }

    /// Reads whichever stream is ready until both are closed, until `deadline` passes, or until one of
    /// `interrupts` is pending.
    fn wait_for_close(
        &mut self,
        deadline: Option<Instant>,
        interrupts: Option<&Interrupts>,
    ) -> io::Result<Waited> {
        while self.is_open() {
            if pending(interrupts) {
                return Ok(Waited::Interrupted);
            }
            let remaining =
                deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if remaining.is_some_and(|remaining| remaining.is_zero()) {
                return Ok(Waited::Expired);
            }
            let wait = match (remaining, interrupts) {
                (Some(remaining), Some(_)) => Some(remaining.min(SLICE)),
                (None, Some(_)) => Some(SLICE),
                (remaining, None) => remaining,
            };
            self.read_once(wait.map(timespec))?;
        }
        Ok(Waited::Ended)
    }

    /// Polls the open streams once, for at most `timeout`, and reads those that are ready: `false` when none was
    /// within that time. A poll that is interrupted reads nothing and answers `true`.
    fn read_once(&mut self, timeout: Option<Timespec>) -> io::Result<bool> {
        let writable = self.input.as_ref().filter(|input| !input.bytes.is_empty());
        let (out_ready, err_ready, input_ready) = {
            let mut fds = Vec::new();
            if let Some(out) = &self.out {
                fds.push(PollFd::new(out, PollFlags::IN));
            }
            if let Some(err) = &self.err {
                fds.push(PollFd::new(err, PollFlags::IN));
            }
            if let Some(input) = writable {
                fds.push(PollFd::new(&input.writer, PollFlags::OUT));
            }
            match poll(&mut fds, timeout.as_ref()) {
                Ok(_) => {}
                Err(Errno::INTR) => return Ok(true),
                Err(errno) => return Err(errno.into()),
            }
            let mut ready = fds.iter().map(|fd| !fd.revents().is_empty());
            let out_ready = self.out.is_some() && ready.next().unwrap_or(false);
            let err_ready = self.err.is_some() && ready.next().unwrap_or(false);
            let input_ready = writable.is_some() && ready.next().unwrap_or(false);
            (out_ready, err_ready, input_ready)
        };
        if out_ready && read_some(self.out.as_mut(), &mut self.stdout)? {
            self.out = None;
        }
        if err_ready && read_some(self.err.as_mut(), &mut self.stderr)? {
            self.err = None;
        }
        if let Some(input) = self.input.as_mut() {
            if input_ready && input.send()? {
                self.input = None;
            } else if input.bytes.is_empty() {
                match input.ack {
                    Some((marker, next)) if self.stdout.ends_with(marker) => {
                        input.ack = None;
                        input.bytes = next();
                        if input.bytes.is_empty() {
                            self.input = None;
                        }
                    }
                    Some(_) if self.out.is_some() => {}
                    _ => self.input = None,
                }
            }
        }
        Ok(out_ready || err_ready || input_ready)
    }

    /// Reads what the open streams hold now, without waiting for a writer, for at most [`SLICE`]. The read
    /// errors are ignored: the child is dead.
    fn read_ready(&mut self) {
        let stop = Instant::now() + SLICE;
        while self.is_open() && Instant::now() < stop {
            if !matches!(self.read_once(Some(timespec(Duration::ZERO))), Ok(true)) {
                break;
            }
        }
    }

    /// Reads what is left of each open stream, until its end. The read errors are ignored: the child is dead.
    fn read_to_end(&mut self) {
        if let Some(out) = self.out.as_mut() {
            let _ = out.read_to_end(&mut self.stdout);
        }
        if let Some(err) = self.err.as_mut() {
            let _ = err.read_to_end(&mut self.stderr);
        }
    }
}

/// Reads what `stream` has ready into `into`: `true` when the stream ended.
fn read_some(stream: Option<&mut impl Read>, into: &mut Vec<u8>) -> io::Result<bool> {
    let Some(stream) = stream else {
        return Ok(true);
    };
    let mut buffer = [0_u8; 8192];
    loop {
        return match stream.read(&mut buffer) {
            Ok(0) => Ok(true),
            Ok(count) => {
                into.extend_from_slice(&buffer[..count]);
                Ok(false)
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => Err(error),
        };
    }
}

/// Waits until `child` has ended, until `deadline` passes, or until one of `interrupts` is pending.
fn wait_for_exit(
    child: &mut Child,
    deadline: Option<Instant>,
    interrupts: Option<&Interrupts>,
) -> io::Result<Waited> {
    loop {
        if child.try_wait()?.is_some() {
            return Ok(Waited::Ended);
        }
        if pending(interrupts) {
            return Ok(Waited::Interrupted);
        }
        let remaining = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if remaining.is_some_and(|remaining| remaining.is_zero()) {
            return Ok(Waited::Expired);
        }
        std::thread::sleep(remaining.map_or(EXIT_POLL, |remaining| EXIT_POLL.min(remaining)));
    }
}

/// Whether `finished` is how the port ends `call` once its timeout passes: SIGKILL, with the timeout line of the
/// call as the whole stderr. A call with no timeout has no such ending.
pub(crate) fn is_timeout_ending(call: &Call<'_>, finished: &Finished) -> bool {
    call.timeout.is_some_and(|timeout| {
        finished.exit == Exit::Signal(9)
            && finished.stderr == timeout_line(call, timeout).as_bytes()
    })
}

/// What a timed-out call answers as its stderr: the command and the whole seconds of the
/// timeout. The command of [`Program::Argv`] is its arguments, the first of which names the program.
pub(crate) fn timeout_line(call: &Call<'_>, timeout: Duration) -> String {
    let program = (call.program != Program::Argv).then(|| call.program.name().into());
    let words: Vec<_> = program
        .into_iter()
        .chain(call.args.iter().map(|arg| arg.to_string_lossy()))
        .collect();
    format!(
        "Timeout: the command \"{}\" did not complete in {} secs.",
        words.join(" "),
        timeout.as_secs()
    )
}

/// Whether `path` is a regular file that someone may execute, symbolic links followed.
fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Where the program `name` is on the `PATH` value `path`: the file of that name in the first entry for
/// which `executable` holds, or `None` when it holds in none.
///
/// The entries are separated by `:` and tried in order. An entry is read from `cwd`, the working directory
/// of the call, so an empty entry is that directory. Without a `PATH` the entries are those of
/// [`DEFAULT_PATH`].
pub(crate) fn find_program(
    name: impl AsRef<Path>,
    path: Option<&OsStr>,
    cwd: &Path,
    executable: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    path.unwrap_or(OsStr::new(DEFAULT_PATH))
        .as_bytes()
        .split(|byte| *byte == b':')
        .map(|entry| cwd.join(OsStr::from_bytes(entry)).join(name.as_ref()))
        .find(|candidate| executable(candidate))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[test]
    fn signal_errors_preserve_the_os_result_without_probing_a_released_pid() {
        assert!(matches!(
            signal_error(Errno::SRCH),
            SignalError::NoSuchProcess
        ));
        assert!(matches!(
            signal_error(Errno::PERM),
            SignalError::NotPermitted
        ));
        let SignalError::Other(error) = signal_error(Errno::INVAL) else {
            panic!("other errors retain their OS cause");
        };
        assert_eq!(error.raw_os_error(), Some(Errno::INVAL.raw_os_error()));
    }

    #[test]
    fn the_provider_clock_does_not_decrease() {
        let host = ProviderSystem::new();
        let before = host.monotonic();
        assert!(host.monotonic() >= before);
    }

    #[test]
    fn the_provider_sleep_advances_the_monotonic_clock() {
        let host = ProviderSystem::new();
        let before = host.monotonic();
        let duration = Duration::from_millis(10);
        host.sleep(duration);
        assert!(host.monotonic() - before >= duration);
    }

    #[test]
    fn the_provider_answers_the_compiled_operating_system() {
        assert_eq!(ProviderSystem::new().os(), std::env::consts::OS);
    }

    fn found(path: Option<&str>, executables: &[&str]) -> (Option<PathBuf>, Vec<PathBuf>) {
        let asked = RefCell::new(Vec::new());
        let found = find_program(
            "git",
            path.map(OsStr::new),
            Path::new("/work"),
            &|candidate| {
                asked.borrow_mut().push(candidate.to_path_buf());
                executables.iter().any(|held| Path::new(held) == candidate)
            },
        );
        (found, asked.into_inner())
    }

    fn environment(snapshot: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
        child_environment(
            snapshot
                .iter()
                .map(|(name, value)| (OsStr::new(*name), OsStr::new(*value))),
        )
    }

    #[test]
    fn the_first_entry_that_holds_an_executable_wins() {
        let (program, asked) = found(Some("/a:/b:/c"), &["/b/git", "/c/git"]);

        assert_eq!(program, Some(PathBuf::from("/b/git")));
        assert_eq!(asked, [Path::new("/a/git"), Path::new("/b/git")]);
    }

    #[test]
    fn an_entry_whose_file_is_not_executable_is_skipped() {
        // The predicate is what tells a file that may be executed from one that may not.
        let (program, asked) = found(Some("/plain:/real"), &["/real/git"]);

        assert_eq!(program, Some(PathBuf::from("/real/git")));
        assert_eq!(asked.len(), 2);
    }

    #[test]
    fn an_empty_entry_is_the_working_directory() {
        for path in [":/a", "/a:", "/a::/b", ""] {
            let (program, _) = found(Some(path), &["/work/git"]);

            assert_eq!(program, Some(PathBuf::from("/work/git")), "{path:?}");
        }
    }

    #[test]
    fn a_relative_entry_is_read_from_the_working_directory() {
        let (program, _) = found(Some("tools"), &["/work/tools/git"]);

        assert_eq!(program, Some(PathBuf::from("/work/tools/git")));
    }

    #[test]
    fn an_unset_path_searches_bin_and_then_usr_bin() {
        let (program, asked) = found(None, &[]);

        assert_eq!(program, None);
        assert_eq!(asked, [Path::new("/bin/git"), Path::new("/usr/bin/git")]);

        let (program, _) = found(None, &["/usr/bin/git", "/bin/git"]);
        assert_eq!(program, Some(PathBuf::from("/bin/git")));
    }

    #[test]
    fn no_entry_with_an_executable_finds_nothing() {
        assert_eq!(found(Some("/a:/b"), &["/c/git"]).0, None);
    }

    #[test]
    fn a_child_gets_the_snapshot_without_the_launch_time() {
        let environment = environment(&[
            ("HOME", "/home/someone"),
            ("WINTER_LAUNCH_TIME", "1700000000000000000"),
            (
                "TRACEPARENT",
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            ),
            ("TRACESTATE", "vendor=value"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1"),
        ]);

        let names: Vec<&OsStr> = environment.keys().map(OsString::as_os_str).collect();
        assert_eq!(
            names,
            [
                "GIT_SSH_COMMAND",
                "HOME",
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                "TRACEPARENT",
                "TRACESTATE"
            ]
        );
        assert_eq!(environment[OsStr::new("HOME")], "/home/someone");
        assert_eq!(
            environment[OsStr::new("TRACEPARENT")],
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"
        );
        assert_eq!(environment[OsStr::new("TRACESTATE")], "vendor=value");
    }

    #[test]
    fn the_ssh_command_is_the_default_only_when_the_snapshot_has_none() {
        assert_eq!(
            environment(&[])[OsStr::new(SSH_COMMAND)],
            "ssh -o ConnectTimeout=10 -o ServerAliveInterval=30 -o ServerAliveCountMax=3"
        );
        assert_eq!(
            environment(&[(SSH_COMMAND, "ssh -v")])[OsStr::new(SSH_COMMAND)],
            "ssh -v"
        );
        assert_eq!(
            environment(&[(SSH_COMMAND, "")])[OsStr::new(SSH_COMMAND)],
            ""
        );
    }

    #[test]
    fn the_base_environment_preserves_the_message_locale() {
        let environment = environment(&[("LANGUAGE", "de"), ("LC_ALL", "de_DE.UTF-8")]);

        assert_eq!(environment[OsStr::new("LANGUAGE")], "de");
        assert_eq!(environment[OsStr::new("LC_ALL")], "de_DE.UTF-8");
    }

    #[test]
    fn a_name_and_a_value_that_are_not_utf_8_reach_the_child_as_given() {
        let name = OsStr::from_bytes(b"NAME\xff");
        let value = OsStr::from_bytes(b"value\xfe");

        let environment = child_environment([(name, value)].into_iter());

        assert_eq!(environment.get(name).map(OsString::as_os_str), Some(value));
    }

    #[test]
    fn an_exit_is_its_code_or_minus_its_signal() {
        assert_eq!(Exit::Code(128).number(), 128);
        assert_eq!(Exit::Signal(9).number(), -9);
    }

    /// The file a call of `program` with the variables `env` starts, from a snapshot with a virtual environment
    /// first on its `PATH`, and the files asked on the way. Every candidate that is held is executable.
    fn located(
        program: Program,
        env: &[(&OsStr, &OsStr)],
        held: &[&str],
    ) -> (Option<PathBuf>, Vec<PathBuf>) {
        let programs = OsPrograms::new(&virtual_snapshot(), false);
        let call = Call {
            program,
            args: &[],
            cwd: Path::new("/work"),
            timeout: None,
            env,
            remove: &[],
            stdin: Stdin::Null,
            group: Group::Inherit,
            interrupts: None,
        };
        let asked = RefCell::new(Vec::new());
        let found = programs.locate(&call, &|candidate| {
            asked.borrow_mut().push(candidate.to_path_buf());
            held.iter().any(|held| Path::new(held) == candidate)
        });
        (found.ok(), asked.into_inner())
    }

    fn virtual_snapshot() -> ProcessEnv {
        ProcessEnv::from_vars(
            [
                ("VIRTUAL_ENV", "/venv/"),
                ("PATH", "/venv/bin:/venv/./bin:/venv/bin/:/later"),
            ]
            .map(|(name, value)| (name.into(), value.into())),
        )
    }

    const HELD: [&str; 4] = [
        "/venv/bin/winter-workspace",
        "/venv/bin/git",
        "/later/winter-workspace",
        "/later/git",
    ];

    #[test]
    fn workspace_is_found_past_the_virtual_environment_the_scrub_dropped() {
        let scrub = crate::nested::scrubbed(&virtual_snapshot());
        let env: Vec<(&OsStr, &OsStr)> = scrub
            .env
            .iter()
            .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
            .collect();

        let (program, asked) = located(Program::Workspace, &env, &HELD);

        assert_eq!(program, Some(PathBuf::from("/later/winter-workspace")));
        assert_eq!(asked, [Path::new("/later/winter-workspace")]);
    }

    #[test]
    fn workspace_without_a_path_of_its_own_is_searched_for_in_that_of_the_snapshot() {
        let other = [(OsStr::new("HOME"), OsStr::new("/home/a"))];

        let (program, _) = located(Program::Workspace, &other, &HELD);

        assert_eq!(program, Some(PathBuf::from("/venv/bin/winter-workspace")));
    }

    #[test]
    fn the_last_path_a_call_sets_is_the_one_workspace_is_searched_for_in() {
        let env = [
            (OsStr::new("PATH"), OsStr::new("/venv/bin")),
            (OsStr::new("PATH"), OsStr::new("/later")),
        ];

        let (program, _) = located(Program::Workspace, &env, &HELD);

        assert_eq!(program, Some(PathBuf::from("/later/winter-workspace")));
    }

    #[test]
    fn git_is_searched_for_in_the_path_of_the_snapshot_whatever_the_call_sets() {
        let env = [(OsStr::new("PATH"), OsStr::new("/later"))];

        let (program, _) = located(Program::Git, &env, &HELD);

        assert_eq!(program, Some(PathBuf::from("/venv/bin/git")));
    }

    #[test]
    fn the_programs_answer_the_controlling_terminal_they_were_given() {
        let programs = || OsPrograms::new(&virtual_snapshot(), false);

        assert!(!programs().has_controlling_terminal());
        assert!(
            programs()
                .with_controlling_terminal(true)
                .has_controlling_terminal()
        );
        assert!(
            !programs()
                .with_controlling_terminal(false)
                .has_controlling_terminal()
        );
    }

    #[test]
    fn a_port_without_streaming_reports_unsupported() {
        struct CaptureOnly;
        impl RunPrograms for CaptureOnly {
            fn run(&self, _: &Call<'_>) -> io::Result<Finished> {
                unreachable!("stream must not fall back to capture");
            }
        }
        let call = Call {
            program: Program::Shell,
            args: &[],
            cwd: Path::new("/"),
            timeout: None,
            env: &[],
            remove: &[],
            stdin: Stdin::Null,
            group: Group::Inherit,
            interrupts: None,
        };
        assert!(!CaptureOnly.has_controlling_terminal());
        assert_eq!(
            CaptureOnly
                .stream(&call, &mut |_| unreachable!("no output"))
                .expect_err("unsupported")
                .into_io()
                .kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            CaptureOnly
                .stream_until(&call, &|| unreachable!("nothing started"), &mut |_| {
                    unreachable!("no output")
                })
                .expect_err("unsupported")
                .kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn the_children_of_a_listing_are_the_pids_whose_parent_is_it() {
        let listing = "  12     1\n  13    12\n  14    13\n  15    12\n\nnot a line\n  x 12\n";
        assert_eq!(children_in_listing(listing, 12), vec![13, 15]);
        assert!(children_in_listing(listing, 99).is_empty());
    }
}
