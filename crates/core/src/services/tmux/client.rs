//! The calls to the shared tmux server, the environment they run with, the session name, and the ownership of a
//! session.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::declarations::Declarations;
use super::{HEIGHT, MARK_SCOPE, MARK_WORKSPACE, SOCKET, WIDTH};
use crate::files::ReadFiles;
use crate::process::{Interrupts, ProcessEnv};
use crate::programs::{
    Call, Exit, Finished, Group, OsPrograms, Program, RunPrograms, Stdin, find_program,
    is_timeout_ending,
};
use crate::services::host::ProviderHost;
use crate::services::provider::{Invocation, ProviderFailure, RuntimeUnavailable};

/// The socket of the default server of the user, which no action of this provider reaches.
const DEFAULT_SOCKET: &str = "default";

/// The `PATH` the server is started with. Panes are login shells, which rebuild their own.
pub(super) const SERVER_PATH: &str =
    "/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// The names of the snapshot that reach the server, each when set. Every `LC_*` name does as well.
const KEPT: [&str; 18] = [
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "TMPDIR",
    "TMUX_TMPDIR",
    "XDG_RUNTIME_DIR",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "SSH_ASKPASS",
    "KRB5CCNAME",
    "DISPLAY",
    "XAUTHORITY",
    "WAYLAND_DISPLAY",
    "DBUS_SESSION_BUS_ADDRESS",
    "__CF_USER_TEXT_ENCODING",
];

/// Whether the server environment holds the variable `name` of the snapshot: a kept name, or an `LC_*` one.
pub(super) fn is_kept(name: &str) -> bool {
    name.starts_with("LC_") || KEPT.contains(&name)
}

/// The name of the session of a scope: `<prefix>-<scope>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionName(String);

impl SessionName {
    /// The name `name` as it is, whatever its prefix.
    pub(super) fn of(name: &str) -> Self {
        Self(name.to_owned())
    }

    /// The name as tmux is given it.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The target of the session as a whole: exact, and colon-terminated so that a `.` in the name is not read as
    /// a pane separator.
    fn target(&self) -> String {
        format!("={}:", self.0)
    }

    /// The target of one pane, `<window>.<pane>`.
    fn pane_target(&self, pane: &str) -> String {
        format!("={}:{pane}", self.0)
    }
}

/// The name of the session of `scope`: the declared `session_prefix`, else the service prefix of the workspace,
/// then `-` and the scope.
pub fn session_name(
    declarations: &Declarations,
    call: &Invocation<'_, '_>,
    scope: &str,
) -> Result<SessionName, ProviderFailure> {
    session_name_for(declarations, call.service_prefix, scope)
}

/// [`session_name`] over a service prefix instead of an invocation.
pub fn session_name_for(
    declarations: &Declarations,
    service_prefix: &str,
    scope: &str,
) -> Result<SessionName, ProviderFailure> {
    let declared = declarations
        .session_prefix
        .as_deref()
        .filter(|prefix| !prefix.is_empty());
    let prefix = declared
        .or(Some(service_prefix).filter(|prefix| !prefix.is_empty()))
        .ok_or_else(|| {
            fail(format!(
                "{scope}: no session prefix: neither `session_prefix` of the tmux declarations nor the \
                 `service_prefix` of the workspace is set"
            ))
        })?;
    Ok(SessionName(format!("{prefix}-{scope}")))
}

/// One session of the server, with the marks this binary writes at its creation, each empty when unset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub name: String,
    pub workspace: String,
    pub scope: String,
}

/// Whose a session of a name is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ownership {
    /// No session of that exact name, or no server.
    Absent,
    /// Marked by this workspace for this scope.
    Owned,
    /// Marked by another workspace, or for another scope of this one.
    Foreign { workspace: String },
    /// A session of that name that carries no workspace mark.
    Unmarked,
}

/// One pane of a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pane {
    /// `<window_index>.<pane_index>`.
    pub target: String,
    pub pid: u32,
}

/// Whether `row` is marked by the workspace at `root` for `scope`.
pub(super) fn owns(row: &SessionRow, root: &str, scope: &str) -> bool {
    !row.workspace.is_empty() && row.workspace == root && row.scope == scope
}

/// The ownership of `name` among `rows`, comparing names byte for byte.
pub(super) fn classify(
    rows: &[SessionRow],
    name: &SessionName,
    root: &str,
    scope: &str,
) -> Ownership {
    match rows.iter().find(|row| row.name == name.0) {
        None => Ownership::Absent,
        Some(row) if row.workspace.is_empty() => Ownership::Unmarked,
        Some(row) if owns(row, root, scope) => Ownership::Owned,
        Some(row) => Ownership::Foreign {
            workspace: row.workspace.clone(),
        },
    }
}

/// The calls to the tmux server of the user, over the program port.
pub struct TmuxClient<'a> {
    programs: &'a dyn RunPrograms,
    /// The absolute path found on the `PATH` of the snapshot.
    tmux: PathBuf,
    cwd: &'a Path,
    /// The canonical root of the workspace, which marks the sessions this client creates.
    root: String,
    /// The server environment: what each call sets, and what it removes.
    env: Vec<(OsString, OsString)>,
    remove: Vec<OsString>,
}

impl<'a> TmuxClient<'a> {
    /// The client of the invocation, with the tmux of the snapshot's `PATH` found. Fails, before any program
    /// starts, when there is none.
    pub fn new(call: &Invocation<'a, '_>) -> Result<Self, ProviderFailure> {
        Self::observer(
            call.programs,
            call.host,
            call.files,
            call.root,
            call.snapshot,
        )
    }

    /// A client for observation alone, which holds no invocation; [`TmuxClient::new`] is this over the
    /// invocation's parts. Fails, before any program starts, when there is no tmux on the `PATH` of `snapshot`.
    pub fn observer(
        programs: &'a dyn RunPrograms,
        host: &dyn ProviderHost,
        files: &dyn ReadFiles,
        root: &'a Path,
        snapshot: &ProcessEnv,
    ) -> Result<Self, ProviderFailure> {
        let path = snapshot.get("PATH");
        let tmux = find_program("tmux", path, root, &|candidate| {
            host.is_executable(candidate)
        })
        .ok_or_else(|| {
            fail(
                "tmux not found on PATH: install tmux, which the tmux provider requires".to_owned(),
            )
        })?;
        let (env, remove) = server_environment(snapshot, root);
        Ok(Self {
            programs,
            tmux,
            cwd: root,
            root: files.resolve(root).to_string_lossy().into_owned(),
            env,
            remove,
        })
    }

    /// Every session of the server; none when there is no server.
    pub fn sessions(&self) -> Result<Vec<SessionRow>, ProviderFailure> {
        self.sessions_on(Some(SOCKET))
    }

    /// Every session of the server on `socket`, the default server for `None`; none when there is no server.
    fn sessions_on(&self, socket: Option<&str>) -> Result<Vec<SessionRow>, ProviderFailure> {
        let socket = socket.unwrap_or(DEFAULT_SOCKET);
        let format = format!("#{{session_name}}\t#{{{MARK_WORKSPACE}}}\t#{{{MARK_SCOPE}}}");
        let finished = self.run_on(socket, &["list-sessions", "-F", &format])?;
        if finished.exit == Exit::Code(0) {
            return Ok(String::from_utf8_lossy(&finished.stdout)
                .lines()
                .filter(|line| !line.is_empty())
                .map(|line| {
                    let mut fields = line.splitn(3, '\t');
                    let mut next = || fields.next().unwrap_or_default().to_owned();
                    SessionRow {
                        name: next(),
                        workspace: next(),
                        scope: next(),
                    }
                })
                .collect());
        }
        if no_server(&String::from_utf8_lossy(&finished.stderr)) {
            return Ok(Vec::new());
        }
        Err(fail(format!(
            "tmux -L {socket} list-sessions failed (exit {}): {}",
            finished.exit.number(),
            stderr(&finished)
        )))
    }

    /// Every session of the default server, `tmux -L default`; none when there is no server.
    pub(super) fn default_sessions(&self) -> Result<Vec<SessionRow>, ProviderFailure> {
        self.sessions_on(None)
    }

    /// Whether the session `name` exists: `tmux -L winter has-session -t =<name>:`, killed after `timeout`. A
    /// session that is not there, or no server, is `false`; any other ending, a timeout included, is a failure.
    pub fn has_session(
        &self,
        name: &SessionName,
        timeout: Duration,
    ) -> Result<bool, ProviderFailure> {
        let target = name.target();
        let finished = self.run_words_timed(
            &[
                OsStr::new("has-session"),
                OsStr::new("-t"),
                OsStr::new(&target),
            ],
            Some(timeout),
        )?;
        let stderr_text = String::from_utf8_lossy(&finished.stderr);
        match finished.exit {
            Exit::Code(0) => Ok(true),
            Exit::Code(1)
                if no_server(&stderr_text) || stderr_text.contains("can't find session") =>
            {
                Ok(false)
            }
            _ => Err(self.failed(name, "has-session", &finished)),
        }
    }

    /// What `tmux -V` answers.
    pub(super) fn version(&self) -> Result<Finished, ProviderFailure> {
        self.run_args(&[OsStr::new("-V")], None, None)
    }

    /// The `NAME=VALUE` lines of the global environment of the shared server; `None` when there is no server.
    pub(super) fn global_environment(&self) -> Result<Option<Vec<String>>, ProviderFailure> {
        let finished = self.run(&["show-environment", "-g"])?;
        if finished.exit == Exit::Code(0) {
            return Ok(Some(
                String::from_utf8_lossy(&finished.stdout)
                    .lines()
                    .map(str::to_owned)
                    .collect(),
            ));
        }
        if no_server(&String::from_utf8_lossy(&finished.stderr)) {
            return Ok(None);
        }
        Err(fail(format!(
            "tmux -L {SOCKET} show-environment -g failed (exit {}): {}",
            finished.exit.number(),
            stderr(&finished)
        )))
    }

    /// Whose the session `name` of `scope` is.
    pub fn ownership(&self, name: &SessionName, scope: &str) -> Result<Ownership, ProviderFailure> {
        Ok(classify(&self.sessions()?, name, &self.root, scope))
    }

    /// Creates the session `name` of `scope` in `scope_root`, marked in the same command with the root of the
    /// workspace and the scope.
    pub fn create(
        &self,
        name: &SessionName,
        scope: &str,
        scope_root: &Path,
    ) -> Result<(), ProviderFailure> {
        let (width, height) = (WIDTH.to_string(), HEIGHT.to_string());
        let target = name.target();
        let finished = self.run_words(&[
            "new-session".as_ref(),
            "-d".as_ref(),
            "-s".as_ref(),
            name.0.as_ref(),
            "-c".as_ref(),
            scope_root.as_os_str(),
            "-x".as_ref(),
            width.as_ref(),
            "-y".as_ref(),
            height.as_ref(),
            ";".as_ref(),
            "set-option".as_ref(),
            "-t".as_ref(),
            target.as_ref(),
            MARK_WORKSPACE.as_ref(),
            self.root.as_ref(),
            ";".as_ref(),
            "set-option".as_ref(),
            "-t".as_ref(),
            target.as_ref(),
            MARK_SCOPE.as_ref(),
            scope.as_ref(),
        ])?;
        self.succeeded(name, "new-session", &finished)
    }

    /// The window indexes of the session.
    pub fn windows(&self, name: &SessionName) -> Result<Vec<String>, ProviderFailure> {
        let finished = self.run(&[
            "list-windows",
            "-t",
            &name.target(),
            "-F",
            "#{window_index}",
        ])?;
        self.succeeded(name, "list-windows", &finished)?;
        Ok(String::from_utf8_lossy(&finished.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Every pane of the session, with the pid of its shell; a line that does not parse is skipped.
    pub fn panes(&self, name: &SessionName) -> Result<Vec<Pane>, ProviderFailure> {
        let finished = self.run(&[
            "list-panes",
            "-s",
            "-t",
            &name.target(),
            "-F",
            "#{window_index}.#{pane_index} #{pane_pid}",
        ])?;
        self.succeeded(name, "list-panes", &finished)?;
        Ok(String::from_utf8_lossy(&finished.stdout)
            .lines()
            .filter_map(|line| {
                let (target, pid) = line.split_once(' ')?;
                Some(Pane {
                    target: target.to_owned(),
                    pid: pid.trim().parse().ok()?,
                })
            })
            .collect())
    }

    /// Types `line` into the pane `<window>.<pane>` and presses enter.
    pub fn send(&self, name: &SessionName, pane: &str, line: &str) -> Result<(), ProviderFailure> {
        let finished = self.run(&["send-keys", "-t", &name.pane_target(pane), line, "Enter"])?;
        self.succeeded(name, "send-keys", &finished)
    }

    /// What the pane `<window>.<pane>` shows.
    pub fn capture(&self, name: &SessionName, pane: &str) -> Result<String, ProviderFailure> {
        let finished = self.run(&["capture-pane", "-t", &name.pane_target(pane), "-p"])?;
        self.succeeded(name, "capture-pane", &finished)?;
        Ok(String::from_utf8_lossy(&finished.stdout).into_owned())
    }

    /// `<socket>,<pid>,<session id>` of the server for the session, the id without its `$`.
    pub fn hook_client_value(&self, name: &SessionName) -> Result<String, ProviderFailure> {
        let finished = self.run(&[
            "display-message",
            "-p",
            "-t",
            &name.target(),
            "#{socket_path},#{pid},#{session_id}",
        ])?;
        self.succeeded(name, "display-message", &finished)?;
        let text = String::from_utf8_lossy(&finished.stdout);
        let text = text.trim_end_matches(['\n', '\r']);
        let mut fields = text.rsplitn(3, ',');
        match (fields.next(), fields.next(), fields.next()) {
            (Some(id), Some(pid), Some(socket)) => {
                Ok(format!("{socket},{pid},{}", id.trim_start_matches('$')))
            }
            _ => Err(fail(format!(
                "{}: tmux answered `{text}`, not <socket>,<pid>,<session id>",
                name.0
            ))),
        }
    }

    /// Ends the session. An exit of 1 is checked against the sessions listed again: a session that is still there
    /// is a failure.
    pub fn kill(&self, name: &SessionName) -> Result<(), ProviderFailure> {
        let finished = self.run(&["kill-session", "-t", &name.target()])?;
        match finished.exit {
            Exit::Code(0) => Ok(()),
            Exit::Code(1) => {
                if self.sessions()?.iter().any(|row| row.name == name.0) {
                    Err(self.failed(name, "kill-session", &finished))
                } else {
                    Ok(())
                }
            }
            _ => Err(self.failed(name, "kill-session", &finished)),
        }
    }

    fn succeeded(
        &self,
        name: &SessionName,
        command: &str,
        finished: &Finished,
    ) -> Result<(), ProviderFailure> {
        if finished.exit == Exit::Code(0) {
            Ok(())
        } else {
            Err(self.failed(name, command, finished))
        }
    }

    fn failed(&self, name: &SessionName, command: &str, finished: &Finished) -> ProviderFailure {
        fail(format!(
            "{}: tmux -L {SOCKET} {command} failed (exit {}): {}",
            name.0,
            finished.exit.number(),
            stderr(finished)
        ))
    }

    fn run(&self, words: &[&str]) -> Result<Finished, ProviderFailure> {
        self.run_on(SOCKET, words)
    }

    fn run_on(&self, socket: &str, words: &[&str]) -> Result<Finished, ProviderFailure> {
        let words: Vec<&OsStr> = ["-L", socket]
            .into_iter()
            .chain(words.iter().copied())
            .map(OsStr::new)
            .collect();
        self.run_args(&words, None, None)
    }

    /// One call: `<tmux> -L winter <words>`, with the server environment.
    fn run_words(&self, words: &[&OsStr]) -> Result<Finished, ProviderFailure> {
        self.run_words_timed(words, None)
    }

    /// [`Self::run_words`], killed after `timeout` when there is one.
    fn run_words_timed(
        &self,
        words: &[&OsStr],
        timeout: Option<Duration>,
    ) -> Result<Finished, ProviderFailure> {
        let args: Vec<&OsStr> = [OsStr::new("-L"), OsStr::new(SOCKET)]
            .into_iter()
            .chain(words.iter().copied())
            .collect();
        self.run_args(&args, timeout, None)
    }

    /// One call: `<tmux> <words>`, with the server environment, killed after `timeout` when there is one. The
    /// ending the port gives a call that timed out is a failure.
    fn run_args(
        &self,
        words: &[&OsStr],
        timeout: Option<Duration>,
        interrupts: Option<&Interrupts>,
    ) -> Result<Finished, ProviderFailure> {
        let args: Vec<&OsStr> = std::iter::once(self.tmux.as_os_str())
            .chain(words.iter().copied())
            .collect();
        let env: Vec<(&OsStr, &OsStr)> = self
            .env
            .iter()
            .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
            .collect();
        let remove: Vec<&OsStr> = self.remove.iter().map(OsString::as_os_str).collect();
        let call = Call {
            program: Program::Argv,
            args: &args,
            cwd: self.cwd,
            timeout,
            env: &env,
            remove: &remove,
            stdin: Stdin::Null,
            group: Group::Inherit,
            interrupts: None,
        };
        let result = match interrupts {
            Some(interrupts) => super::bounded_observation(self.programs, &call, interrupts),
            None => self.programs.run(&call),
        };
        let finished = result.map_err(|error| fail(format!("tmux could not be run: {error}")))?;
        match timeout {
            Some(limit) if is_timeout_ending(&call, &finished) => Err(fail(format!(
                "tmux {} gave no answer within {} s",
                described(words),
                limit.as_secs()
            ))),
            _ => Ok(finished),
        }
    }
}

/// Access to an existing Winter socket. Exposes only reads, with no server start or socket-directory creation.
pub(super) struct ExistingClient<'a> {
    client: TmuxClient<'a>,
    socket: PathBuf,
    interrupts: &'a Interrupts,
}

impl<'a> ExistingClient<'a> {
    pub(super) fn new(call: &Invocation<'a, '_>) -> Result<Self, RuntimeUnavailable> {
        // `-L` can create the socket directory even for a list command. Use an explicit `-S` path
        // instead, falling back to unavailable if this tmux build uses another default.
        let base = call
            .snapshot
            .get("TMUX_TMPDIR")
            .filter(|path| !path.is_empty())
            .map(Path::new)
            .unwrap_or_else(|| Path::new("/tmp"));
        let socket = call
            .root
            .join(base)
            .join(format!("tmux-{}", call.host.uid()))
            .join(SOCKET);
        if !call.files.exists(&socket) {
            return Err(RuntimeUnavailable(
                "no existing Winter tmux socket was found",
            ));
        }
        let client =
            TmuxClient::new(call).map_err(|_| RuntimeUnavailable("tmux is not available"))?;
        Ok(Self {
            client,
            socket,
            interrupts: call.interrupts,
        })
    }

    /// Targets the observed session ID and validates the identity and marks included in every pane row.
    /// Never returns PIDs from a session that changed or lost ownership between the two observations.
    pub(super) fn owned_panes(
        &self,
        name: &SessionName,
        scope: &str,
    ) -> Result<Vec<Pane>, RuntimeUnavailable> {
        let unread = RuntimeUnavailable("could not read tmux session ownership");
        let unowned = RuntimeUnavailable("the tmux session is not marked as owned by this scope");
        let changed = RuntimeUnavailable("could not verify tmux session ownership with its panes");
        let identity = format!(
            "#{{session_name}}\t#{{session_id}}\t#{{{MARK_WORKSPACE}}}\t#{{{MARK_SCOPE}}}\t#{{pid}}"
        );
        let listing = self
            .run(&["list-sessions", "-F", &identity])
            .map_err(|_| unread)?;
        if listing.exit != Exit::Code(0) {
            return if no_server(&stderr(&listing)) {
                Ok(Vec::new())
            } else {
                Err(unread)
            };
        }
        let sessions = String::from_utf8_lossy(&listing.stdout);
        let Some(session) = sessions
            .lines()
            .find(|row| row.split('\t').next() == Some(name.as_str()))
        else {
            return Ok(Vec::new());
        };
        let fields: Vec<_> = session.split('\t').collect();
        let [_, id, workspace, marked_scope, server_pid] = fields.as_slice() else {
            return Err(unread);
        };
        if *workspace != self.client.root || *marked_scope != scope {
            return Err(unowned);
        }
        // An ID is exactly a `$` and a number, never a session-name or pattern fallback.
        if id
            .strip_prefix('$')
            .filter(|id| id.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|id| id.parse::<u32>().ok())
            .is_none()
            || server_pid
                .parse::<u32>()
                .ok()
                .filter(|pid| *pid != 0)
                .is_none()
        {
            return Err(unread);
        }

        let format = format!("{identity}\t#{{window_index}}.#{{pane_index}}\t#{{pane_pid}}");
        let listing = self
            .run(&["list-panes", "-s", "-t", id, "-F", &format])
            .map_err(|_| changed)?;
        if listing.exit != Exit::Code(0) || listing.stdout.is_empty() {
            return Err(changed);
        }
        String::from_utf8_lossy(&listing.stdout)
            .lines()
            .map(|row| {
                let (observed, pid) = row.rsplit_once('\t').ok_or(changed)?;
                let (observed, target) = observed.rsplit_once('\t').ok_or(changed)?;
                if observed != session {
                    return Err(changed);
                }
                let pid = pid
                    .parse::<u32>()
                    .ok()
                    .filter(|pid| *pid != 0)
                    .ok_or(changed)?;
                Ok(Pane {
                    target: target.to_owned(),
                    pid,
                })
            })
            .collect()
    }

    fn run(&self, words: &[&str]) -> Result<Finished, ProviderFailure> {
        let args: Vec<&OsStr> = [OsStr::new("-N"), OsStr::new("-S"), self.socket.as_os_str()]
            .into_iter()
            .chain(words.iter().map(OsStr::new))
            .collect();
        self.client.run_args(&args, None, Some(self.interrupts))
    }
}

/// The call as a message names it: the global options of `words` and its subcommand, without the arguments.
fn described(words: &[&OsStr]) -> String {
    let mut named = Vec::new();
    let mut words = words.iter().map(|word| word.to_string_lossy());
    while let Some(word) = words.next() {
        let option = word == "-L";
        named.push(word);
        if option {
            named.extend(words.next());
        } else {
            break;
        }
    }
    named.join(" ")
}

fn fail(message: String) -> ProviderFailure {
    ProviderFailure::new(1, message)
}

fn stderr(finished: &Finished) -> String {
    String::from_utf8_lossy(&finished.stderr).trim().to_owned()
}

/// Whether `stderr` is what tmux says when there is no server on the socket.
fn no_server(stderr: &str) -> bool {
    let stderr = stderr.trim();
    stderr.starts_with("no server running on ")
        || (stderr.starts_with("error connecting to ")
            && (stderr.ends_with("(No such file or directory)")
                || stderr.ends_with("(Connection refused)")))
}

/// What a call to the server sets and removes. The names removed are those of the environment the program port
/// gives every child, git's defaults included, that are not kept, so that the call which starts the server
/// seeds its global environment with no scope's values and none of the port's defaults.
pub(super) fn server_environment(
    snapshot: &ProcessEnv,
    cwd: &Path,
) -> (Vec<(OsString, OsString)>, Vec<OsString>) {
    let kept = |name: &OsStr| {
        let name = name.as_encoded_bytes();
        name.starts_with(b"LC_") || KEPT.iter().any(|kept| kept.as_bytes() == name)
    };
    let env: Vec<(OsString, OsString)> = snapshot
        .pairs()
        .filter(|(name, _)| kept(name))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .chain([("PATH".into(), SERVER_PATH.into())])
        .collect();
    let given = OsPrograms::new(snapshot, false).composed(&Call {
        program: Program::Git,
        args: &[],
        cwd,
        timeout: None,
        env: &[],
        remove: &[],
        stdin: Stdin::Null,
        group: Group::Inherit,
        interrupts: None,
    });
    let set: BTreeSet<&OsStr> = env.iter().map(|(name, _)| name.as_os_str()).collect();
    let remove = given
        .into_keys()
        .filter(|name| !set.contains(name.as_os_str()))
        .collect();
    (env, remove)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Mutex;

    use super::*;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::Interrupts;
    use crate::services::host::MemoryHost;

    /// What one call started.
    #[derive(Debug, Clone)]
    struct Started {
        program: Program,
        args: Vec<String>,
        env: Vec<(String, String)>,
        remove: Vec<String>,
        stdin: Stdin,
        timeout: Option<std::time::Duration>,
    }

    /// A program port that records each call and answers from a queue.
    #[derive(Default)]
    struct Recording {
        started: Mutex<Vec<Started>>,
        answers: Mutex<std::collections::VecDeque<Finished>>,
    }

    impl Recording {
        fn answering(answers: impl IntoIterator<Item = Finished>) -> Self {
            Self {
                answers: Mutex::new(answers.into_iter().collect()),
                ..Self::default()
            }
        }

        fn started(&self) -> Vec<Started> {
            self.started.lock().expect("started").clone()
        }
    }

    impl RunPrograms for Recording {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let text = |value: &OsStr| value.to_string_lossy().into_owned();
            self.started.lock().expect("started").push(Started {
                program: call.program,
                args: call.args.iter().map(|word| text(word)).collect(),
                env: call.env.iter().map(|(n, v)| (text(n), text(v))).collect(),
                remove: call.remove.iter().map(|name| text(name)).collect(),
                stdin: call.stdin,
                timeout: call.timeout,
            });
            Ok(self
                .answers
                .lock()
                .expect("answers")
                .pop_front()
                .unwrap_or_else(|| ok("")))
        }
    }

    fn ok(stdout: &str) -> Finished {
        Finished {
            exit: Exit::Code(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    fn failing(code: i32, stderr: &str) -> Finished {
        Finished {
            exit: Exit::Code(code),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    const TMUX: &str = "/usr/bin/tmux";

    fn snapshot(vars: &[(&str, &str)]) -> ProcessEnv {
        ProcessEnv::from_vars(vars.iter().map(|(n, v)| ((*n).into(), (*v).into())))
    }

    fn host() -> MemoryHost {
        let host = MemoryHost::default();
        host.state
            .lock()
            .expect("state")
            .executable
            .insert(TMUX.into());
        host
    }

    /// Runs `act` with an invocation of `/ws` whose `PATH` holds tmux, over `programs`.
    fn with<T>(
        programs: &Recording,
        vars: &[(&str, &str)],
        prefix: &str,
        act: impl FnOnce(&Invocation<'_, '_>) -> T,
    ) -> T {
        let (host, files) = (host(), MemoryFiles::default());
        let snapshot = snapshot(vars);
        let interrupts = Interrupts::new();
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let call = Invocation {
            root: Path::new("/ws"),
            service_prefix: prefix,
            ports_per_env: 10,
            snapshot: &snapshot,
            files: &files,
            host: &host,
            programs,
            interrupts: &interrupts,
            diagnostics: &mut diagnostics,
        };
        act(&call)
    }

    fn run<T>(
        answers: impl IntoIterator<Item = Finished>,
        act: impl FnOnce(&TmuxClient<'_>) -> T,
    ) -> (T, Vec<Started>) {
        let programs = Recording::answering(answers);
        let answer = with(&programs, &[("PATH", "/usr/bin")], "winter", |call| {
            act(&TmuxClient::new(call).expect("tmux is found"))
        });
        let started = programs.started();
        (answer, started)
    }

    fn named(name: &str) -> SessionName {
        SessionName(name.to_owned())
    }

    fn row(name: &str, workspace: &str, scope: &str) -> SessionRow {
        SessionRow {
            name: name.into(),
            workspace: workspace.into(),
            scope: scope.into(),
        }
    }

    #[test]
    fn every_call_runs_the_absolute_tmux_on_the_shared_socket_with_no_input() {
        let (_, started) = run([], |client| {
            client.sessions().expect("sessions");
            client.windows(&named("winter-alpha")).expect("windows");
            client.panes(&named("winter-alpha")).expect("panes");
            client
                .send(&named("winter-alpha"), "0.1", "ls")
                .expect("send");
            client
                .capture(&named("winter-alpha"), "0.1")
                .expect("capture");
            client.kill(&named("winter-alpha")).expect("kill");
        });

        assert_eq!(started.len(), 6);
        for call in &started {
            assert_eq!(call.program, Program::Argv);
            assert_eq!(call.args[..3], [TMUX, "-L", "winter"]);
            assert_eq!(call.stdin, Stdin::Null);
            assert_eq!(call.timeout, None);
        }
    }

    #[test]
    fn targets_are_exact_and_colon_terminated() {
        let name = named("winter-v1.2");
        let (_, started) = run(
            [
                ok("0\n"),
                ok("0.0 5\n"),
                ok(""),
                ok(""),
                ok("a,1,$2\n"),
                ok(""),
            ],
            |client| {
                client.windows(&name).expect("windows");
                client.panes(&name).expect("panes");
                client.send(&name, "0.1", "ls").expect("send");
                client.capture(&name, "0.1").expect("capture");
                client.hook_client_value(&name).expect("hook");
                client.kill(&name).expect("kill");
            },
        );

        let targets: Vec<&str> = started
            .iter()
            .map(|call| {
                let at = call.args.iter().position(|word| word == "-t").expect("-t");
                call.args[at + 1].as_str()
            })
            .collect();
        assert_eq!(
            targets,
            [
                "=winter-v1.2:",
                "=winter-v1.2:",
                "=winter-v1.2:0.1",
                "=winter-v1.2:0.1",
                "=winter-v1.2:",
                "=winter-v1.2:",
            ]
        );
    }

    #[test]
    fn create_is_one_call_that_creates_and_marks_the_session() {
        let (answer, started) = run([], |client| {
            client.create(&named("winter-alpha"), "alpha", Path::new("/ws/alpha"))
        });

        answer.expect("created");
        assert_eq!(started.len(), 1);
        assert_eq!(
            started[0].args[3..],
            [
                "new-session",
                "-d",
                "-s",
                "winter-alpha",
                "-c",
                "/ws/alpha",
                "-x",
                "200",
                "-y",
                "50",
                ";",
                "set-option",
                "-t",
                "=winter-alpha:",
                "@winter-workspace",
                "/ws",
                ";",
                "set-option",
                "-t",
                "=winter-alpha:",
                "@winter-scope",
                "alpha",
            ]
        );
    }

    #[test]
    fn create_fails_with_the_exit_and_the_stderr() {
        let (answer, _) = run([failing(1, "duplicate session\n")], |client| {
            client.create(&named("winter-alpha"), "alpha", Path::new("/ws/alpha"))
        });

        let failure = answer.expect_err("fails");
        assert_eq!(failure.exit, 1);
        assert!(
            failure.message.contains("winter-alpha"),
            "{}",
            failure.message
        );
        assert!(failure.message.contains("exit 1"), "{}", failure.message);
        assert!(
            failure.message.contains("duplicate session"),
            "{}",
            failure.message
        );
    }

    #[test]
    fn sessions_parse_the_three_fields_with_unset_marks_empty() {
        let (rows, started) = run([ok("winter-a\t/ws\talpha\nwinter-b\t\t\n")], |client| {
            client.sessions().expect("sessions")
        });

        assert_eq!(
            rows,
            [row("winter-a", "/ws", "alpha"), row("winter-b", "", "")]
        );
        assert_eq!(
            started[0].args[3..],
            [
                "list-sessions",
                "-F",
                "#{session_name}\t#{@winter-workspace}\t#{@winter-scope}"
            ]
        );
    }

    #[test]
    fn each_no_server_form_is_no_sessions() {
        for stderr in [
            "no server running on /tmp/tmux-1000/winter\n",
            "error connecting to /tmp/tmux-1000/winter (No such file or directory)\n",
            "error connecting to /tmp/tmux-1000/winter (Connection refused)\n",
        ] {
            let (rows, _) = run([failing(1, stderr)], |client| client.sessions());
            assert_eq!(rows.expect("no rows"), [], "{stderr}");
        }
    }

    #[test]
    fn another_failure_of_sessions_names_the_socket_and_the_stderr() {
        let (answer, _) = run([failing(1, "protocol version mismatch\n")], |client| {
            client.sessions()
        });

        let failure = answer.expect_err("fails");
        assert_eq!(failure.exit, 1);
        assert!(failure.message.contains("-L winter"), "{}", failure.message);
        assert!(
            failure.message.contains("protocol version mismatch"),
            "{}",
            failure.message
        );
    }

    #[test]
    fn kill_is_done_at_exit_0_without_listing() {
        let (answer, started) = run([ok("")], |client| client.kill(&named("winter-a")));

        answer.expect("done");
        assert_eq!(started.len(), 1);
    }

    #[test]
    fn kill_fails_at_exit_1_when_the_name_is_still_listed() {
        let (answer, started) = run([failing(1, "boom"), ok("winter-a\t/ws\ta\n")], |client| {
            client.kill(&named("winter-a"))
        });

        let failure = answer.expect_err("still listed");
        assert!(failure.message.contains("boom"), "{}", failure.message);
        assert_eq!(started.len(), 2);
    }

    #[test]
    fn kill_is_done_at_exit_1_when_the_name_is_gone_and_another_prefix_remains() {
        let (answer, _) = run(
            [
                failing(1, "can't find session"),
                ok("winter-alpha\t/ws\ta\n"),
            ],
            |client| client.kill(&named("winter-a")),
        );

        answer.expect("gone");
    }

    #[test]
    fn kill_fails_at_another_exit_without_listing() {
        let (answer, started) = run([failing(2, "bad")], |client| {
            client.kill(&named("winter-a"))
        });

        answer.expect_err("fails");
        assert_eq!(started.len(), 1);
    }

    #[test]
    fn panes_split_at_the_first_space_and_skip_a_line_with_no_pid() {
        let (panes, _) = run([ok("0.0 100\n0.1 x\nnospace\n1.0 200\n")], |client| {
            client.panes(&named("winter-a")).expect("panes")
        });

        assert_eq!(
            panes,
            [
                Pane {
                    target: "0.0".into(),
                    pid: 100
                },
                Pane {
                    target: "1.0".into(),
                    pid: 200
                },
            ]
        );
    }

    #[test]
    fn windows_are_the_non_empty_lines() {
        let (windows, _) = run([ok("0\n\n1\n")], |client| {
            client.windows(&named("winter-a"))
        });

        assert_eq!(windows.expect("windows"), ["0", "1"]);
    }

    #[test]
    fn the_hook_client_value_parses_from_the_last_two_commas_and_drops_the_dollar() {
        let (value, _) = run([ok("/tmp/a,b/winter,4242,$7\n")], |client| {
            client.hook_client_value(&named("winter-a"))
        });

        assert_eq!(value.expect("value"), "/tmp/a,b/winter,4242,7");
    }

    #[test]
    fn a_hook_client_value_of_two_fields_fails() {
        let (value, _) = run([ok("4242,$7\n")], |client| {
            client.hook_client_value(&named("winter-a"))
        });

        value.expect_err("two fields");
    }

    #[test]
    fn the_server_environment_removes_the_scope_and_the_port_defaults_and_sets_the_kept_names() {
        let programs = Recording::default();
        let vars = [
            ("PATH", "/usr/bin"),
            ("HOME", "/home/u"),
            ("LC_CTYPE", "C.UTF-8"),
            ("WINTER_ENV", "alpha"),
            ("VIRTUAL_ENV", "/venv"),
            ("EDITOR", "vi"),
        ];
        with(&programs, &vars, "winter", |call| {
            TmuxClient::new(call)
                .expect("client")
                .sessions()
                .expect("sessions");
        });

        let call = &programs.started()[0];
        for name in [
            "WINTER_ENV",
            "VIRTUAL_ENV",
            "GIT_SSH_COMMAND",
            "EDITOR",
            "LC_ALL",
            "LANGUAGE",
        ] {
            assert!(call.remove.iter().any(|removed| removed == name), "{name}");
        }
        assert!(
            !call
                .remove
                .iter()
                .any(|removed| removed == "HOME" || removed == "LC_CTYPE")
        );
        let env: std::collections::BTreeMap<_, _> = call.env.iter().cloned().collect();
        assert_eq!(env["HOME"], "/home/u");
        assert_eq!(env["LC_CTYPE"], "C.UTF-8");
        assert_eq!(env["PATH"], SERVER_PATH);
        assert!(
            env.keys().all(|name| !name.starts_with("WINTER_")),
            "{env:?}"
        );
    }

    #[test]
    fn a_kept_name_the_snapshot_does_not_set_is_not_set() {
        let programs = Recording::default();
        with(&programs, &[("PATH", "/usr/bin")], "winter", |call| {
            TmuxClient::new(call)
                .expect("client")
                .sessions()
                .expect("sessions");
        });

        let env = &programs.started()[0].env;
        assert_eq!(env, &[("PATH".to_owned(), SERVER_PATH.to_owned())]);
    }

    #[test]
    fn ownership_of_a_name_is_read_from_the_exact_row() {
        let rows = [
            row("winter-alpha", "/ws", "alpha"),
            row("winter-bare", "", ""),
            row("winter-other", "/elsewhere", "other"),
            row("winter-moved", "/ws", "beta"),
        ];
        let check = |name: &str, scope: &str| classify(&rows, &named(name), "/ws", scope);

        assert_eq!(check("winter-a", "a"), Ownership::Absent);
        assert_eq!(check("winter-alpha", "alpha"), Ownership::Owned);
        assert_eq!(check("winter-bare", "bare"), Ownership::Unmarked);
        assert_eq!(
            check("winter-other", "other"),
            Ownership::Foreign {
                workspace: "/elsewhere".into()
            }
        );
        assert_eq!(
            check("winter-moved", "alpha"),
            Ownership::Foreign {
                workspace: "/ws".into()
            }
        );
    }

    #[test]
    fn ownership_reads_one_sessions_call() {
        let (ownership, started) = run([ok("winter-a\t/ws\ta\n")], |client| {
            client.ownership(&named("winter-a"), "a")
        });

        assert_eq!(ownership.expect("ownership"), Ownership::Owned);
        assert_eq!(started.len(), 1);
    }

    fn declaring(prefix: Option<&str>) -> Declarations {
        Declarations {
            session_prefix: prefix.map(str::to_owned),
            env_file: None,
            layout_hook: None,
            workspace_layout_hook: None,
            logs: Default::default(),
            services: Vec::new(),
            workspace_services: Vec::new(),
        }
    }

    fn named_by(
        declared: Option<&str>,
        service: &str,
        scope: &str,
    ) -> Result<SessionName, ProviderFailure> {
        with(&Recording::default(), &[], service, |call| {
            session_name(&declaring(declared), call, scope)
        })
    }

    #[test]
    fn the_session_prefix_wins_over_the_service_prefix() {
        let name = named_by(Some("mine"), "acme", "alpha").expect("name");
        assert_eq!(name.as_str(), "mine-alpha");
    }

    #[test]
    fn the_service_prefix_names_the_session_without_a_declared_one() {
        for declared in [None, Some("")] {
            let name = named_by(declared, "acme", "workspace").expect("name");
            assert_eq!(name.as_str(), "acme-workspace");
        }
    }

    #[test]
    fn neither_prefix_is_a_failure_naming_both_sources() {
        let failure = named_by(None, "", "alpha").expect_err("no prefix");

        assert_eq!(failure.exit, 1);
        assert!(
            failure.message.contains("session_prefix"),
            "{}",
            failure.message
        );
        assert!(
            failure.message.contains("service_prefix"),
            "{}",
            failure.message
        );
        assert!(failure.message.contains("alpha"), "{}", failure.message);
    }

    #[test]
    fn no_tmux_on_the_path_fails_before_any_call() {
        let programs = Recording::default();
        let failure = with(&programs, &[("PATH", "/elsewhere")], "winter", |call| {
            TmuxClient::new(call).err().expect("not found")
        });

        assert_eq!(failure.exit, 1);
        assert!(
            failure.message.contains("tmux not found on PATH"),
            "{}",
            failure.message
        );
        assert!(failure.message.contains("install"), "{}", failure.message);
        assert!(programs.started().is_empty());
    }

    #[test]
    fn has_session_asks_for_the_exact_target_with_the_timeout_and_answers_by_exit() {
        let timeout = std::time::Duration::from_secs(5);
        let (answers, started) = run(
            [
                ok(""),
                failing(1, "can't find session: winter-a"),
                failing(1, "no server running on /tmp/tmux-1/winter"),
            ],
            |client| {
                (0..3)
                    .map(|_| client.has_session(&named("winter-a"), timeout))
                    .collect::<Vec<_>>()
            },
        );

        let answers: Vec<bool> = answers.into_iter().map(|a| a.expect("answer")).collect();
        assert_eq!(answers, [true, false, false]);
        assert_eq!(
            started[0].args,
            [TMUX, "-L", "winter", "has-session", "-t", "=winter-a:"]
        );
        assert!(started.iter().all(|call| call.timeout == Some(timeout)));
    }

    #[test]
    fn has_session_fails_on_any_other_ending_naming_the_call_and_its_stderr() {
        let (answer, _) = run([failing(2, "protocol version mismatch")], |client| {
            client.has_session(&named("winter-a"), std::time::Duration::from_secs(5))
        });

        let failure = answer.expect_err("a failure");
        assert!(failure.message.contains("has-session"), "{failure:?}");
        assert!(failure.message.contains("protocol version mismatch"));
    }

    #[test]
    fn has_session_that_times_out_says_it_gave_no_answer() {
        let timeout = std::time::Duration::from_secs(3);
        let line = format!(
            "Timeout: the command \"{TMUX} -L winter has-session -t =winter-a:\" did not complete in 3 secs."
        );
        let timed_out = Finished {
            exit: Exit::Signal(9),
            stdout: Vec::new(),
            stderr: line.into_bytes(),
        };

        let (answer, _) = run([timed_out], |client| {
            client.has_session(&named("winter-a"), timeout)
        });

        assert_eq!(
            answer.expect_err("a timeout").message,
            "tmux -L winter has-session gave no answer within 3 s"
        );
    }

    #[test]
    fn every_other_call_still_has_no_timeout() {
        let (_, started) = run([], |client| {
            client.sessions().expect("sessions");
            client.version().expect("version");
        });

        assert!(started.iter().all(|call| call.timeout.is_none()));
    }

    #[test]
    fn an_observer_is_built_from_the_parts_and_fails_without_tmux_as_new_does() {
        let programs = Recording::default();
        let files = MemoryFiles::default();
        let snapshot = snapshot(&[("PATH", "/usr/bin")]);

        let found = TmuxClient::observer(&programs, &host(), &files, Path::new("/ws"), &snapshot);
        let missing = TmuxClient::observer(
            &programs,
            &MemoryHost::default(),
            &files,
            Path::new("/ws"),
            &snapshot,
        );

        assert!(found.is_ok());
        assert!(
            missing
                .err()
                .expect("no tmux")
                .message
                .contains("tmux not found on PATH")
        );
    }

    #[test]
    fn session_name_for_applies_the_same_rule_over_a_service_prefix() {
        let named = |declared, service| session_name_for(&declaring(declared), service, "alpha");

        assert_eq!(
            named(Some("mine"), "acme").expect("name").as_str(),
            "mine-alpha"
        );
        assert_eq!(named(None, "acme").expect("name").as_str(), "acme-alpha");
        assert!(
            named(None, "")
                .expect_err("none")
                .message
                .contains("session_prefix")
        );
    }
}
