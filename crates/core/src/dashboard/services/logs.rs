//! Follow one freshly verified service through its provider, on the dashboard worker.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use super::{Snapshot, clean, collect};
use crate::config_load;
use crate::dashboard::work::WorkerPorts;
use crate::diagnostics::Diagnostics;
use crate::files::LockGuard;
use crate::pattern_match::is_glob;
use crate::process::Interrupts;
use crate::programs::{Call, Ended, Finished, Program, RunPrograms, Stdin};
use crate::services::dispatch::{DispatchPorts, declared_scope};
use crate::services::host::{
    FileId, HttpError, ProcStat, ProviderHost, Proxies, Signal, SignalError,
};
use crate::services::process_compose::instance;
use crate::services::provider::{
    Backend, Closed, Invocation, LogOptions, LogRecord, LogSink, State, Tail,
};
use crate::services::{self, ReadDeclared, tmux};

const LINES: usize = 500;
const LINE_BYTES: usize = 4096;
const BACKLOG_BYTES: usize = 8 * 1024 * 1024;
const UNVERIFIED: &str =
    "Logs unavailable: could not verify a single service owned by this workspace";

struct Sink<'a> {
    scope: &'a str,
    name: &'a str,
    cancelled: &'a (dyn Fn() -> bool + Sync),
    output: &'a Mutex<VecDeque<String>>,
    remaining: &'a AtomicUsize,
}

impl Sink<'_> {
    fn push(&self, text: &str) {
        let end = text.floor_char_boundary(LINE_BYTES);
        let mut line = clean(&text[..end]);
        if end < text.len() || line.len() > LINE_BYTES {
            line.truncate(line.floor_char_boundary(LINE_BYTES - '…'.len_utf8()));
            line.push('…');
        }
        let mut lines = self.output.lock().unwrap_or_else(PoisonError::into_inner);
        if !(self.cancelled)() {
            while lines.len() >= LINES {
                lines.pop_front();
            }
            lines.push_back(line);
        }
    }
}

impl LogSink for Sink<'_> {
    fn record(&mut self, record: LogRecord) -> Result<(), Closed> {
        if (self.cancelled)() || record.env != self.scope || record.svc != self.name {
            return Err(Closed);
        }
        self.remaining.store(BACKLOG_BYTES, Ordering::Relaxed);
        for line in record.msg.split('\n') {
            if (self.cancelled)() {
                return Err(Closed);
            }
            self.push(line);
        }
        Ok(())
    }
}

fn literal(value: &str) -> bool {
    !value.is_empty()
        && !is_glob(value)
        && value.trim() == value
        && !matches!(value, "." | "..")
        && !value.starts_with('-')
        && !value.contains(['/', '\\', ']'])
        && !value.chars().any(char::is_control)
}

pub(super) fn stream(
    ports: &WorkerPorts<'_>,
    root: &Path,
    scope: &str,
    backend: Backend,
    name: &str,
    output: &Mutex<VecDeque<String>>,
) {
    let remaining = AtomicUsize::new(BACKLOG_BYTES);
    let mut sink = Sink {
        scope,
        name,
        cancelled: ports.cancelled,
        output,
        remaining: &remaining,
    };
    if (ports.cancelled)() {
        return;
    }
    if !literal(scope) || !literal(name) {
        return sink.push("Logs unavailable: select one literal scope and service");
    }
    let Ok(workspace) = config_load::load(ports.files, ports.start) else {
        return sink.push("Logs unavailable: could not load the workspace");
    };
    if workspace.root != root || (ports.cancelled)() {
        return sink.push("Logs unavailable: workspace changed; refresh services");
    }
    let patterns = [format!("{scope}/{name}")];
    let mut fresh = Snapshot::default();
    if collect::read(ports, &workspace, &patterns, &mut Vec::new(), &mut fresh).is_err() {
        return sink.push(UNVERIFIED);
    }
    let [row] = fresh.rows.as_slice() else {
        return sink.push(UNVERIFIED);
    };
    if !fresh.problems.is_empty()
        || row.scope != scope
        || row.backend != backend
        || row.status.name != name
        || !row.declared
        || row.foreign
        || row.utility
        || row.unavailable.is_some()
        || row.status.state == State::Unknown
        || !row.sample
        || (ports.cancelled)()
    {
        return sink.push(UNVERIFIED);
    }

    let reader = Reader {
        ports: *ports,
        interrupts: Interrupts::new(),
    };
    let dispatch = DispatchPorts {
        providers: &services::builtin(),
        workspace: &workspace,
        snapshot: ports.env,
        files: ports.files,
        programs: &reader,
        host: ports.host,
        interrupts: &reader.interrupts,
    };
    let mut diagnostics = Diagnostics {
        err: &mut io::sink(),
        log: ports.log,
    };
    let Ok(active) = services::active(&dispatch) else {
        return sink.push(UNVERIFIED);
    };
    let index = services::declared_index(&dispatch, &mut diagnostics, &active, ReadDeclared::Always);
    let mut owner = None;
    for entry in index.entries {
        let Some(Ok(declared)) = entry.declared else {
            return sink.push(UNVERIFIED);
        };
        for service in declared {
            if service.scope == declared_scope(scope) && service.name == name {
                if owner.is_some() || entry.provider.backend() != backend {
                    return sink.push(UNVERIFIED);
                }
                owner = Some(entry.provider);
            }
        }
    }
    let Some(provider) = owner else {
        return sink.push(UNVERIFIED);
    };
    let mut call = Invocation {
        root,
        service_prefix: &workspace.config.service_prefix,
        ports_per_env: workspace.config.ports.ports_per_env,
        snapshot: ports.env,
        files: ports.files,
        programs: &reader,
        host: ports.host,
        interrupts: &reader.interrupts,
        diagnostics: &mut diagnostics,
    };
    if backend == Backend::ProcessCompose {
        let target = instance::PcScope::of(root, scope);
        let Some(state) = instance::read_state(&target, ports.host) else {
            return sink.push(UNVERIFIED);
        };
        if state.sid == 0 || instance::socket_path(&target, &call).ok() != Some(state.socket) {
            return sink.push(UNVERIFIED);
        }
    }
    let owned = || {
        if backend != Backend::Tmux {
            return true;
        }
        let Ok(client) =
            tmux::TmuxClient::observer(&reader, ports.host, ports.files, root, ports.env)
        else {
            return false;
        };
        let Ok(sessions) = client.sessions() else {
            return false;
        };
        let mut matches = sessions
            .iter()
            .filter(|s| Some(&s.name) == row.session.as_ref());
        matches.next().is_some_and(|s| {
            !s.workspace.is_empty()
                && s.workspace == ports.files.resolve(root).to_string_lossy()
                && s.scope == scope
        }) && matches.next().is_none()
    };
    if (ports.cancelled)() || !owned() {
        return sink.push(UNVERIFIED);
    }
    let host = FollowHost {
        reader: &reader,
        owned: &owned,
        remaining: &remaining,
        failed: AtomicBool::new(false),
    };
    call.host = &host;
    let options = LogOptions {
        tail: Tail::Last(LINES as u32),
        since: None,
        until: None,
        follow: true,
        timestamps: false,
    };
    let result = provider.logs(&mut call, &patterns, &options, &mut sink);
    if host.failed.load(Ordering::Relaxed) {
        sink.push("Logs unavailable: unreadable log or backlog exceeds the 8 MiB read limit");
    } else if reader.interrupts.pending() {
        sink.push(UNVERIFIED);
    } else if let Err(error) = result {
        let end = error.message.floor_char_boundary(LINE_BYTES);
        sink.push(&format!(
            "{} logs failed: {}",
            backend.name(),
            &error.message[..end]
        ));
    } else {
        sink.push("Log stream ended; reopen logs to reconnect");
    }
}

/// Docker's follow waits in the program port, including when no lines arrive.
struct Reader<'a> {
    ports: WorkerPorts<'a>,
    interrupts: Interrupts,
}

impl RunPrograms for Reader<'_> {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        if (self.ports.cancelled)() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let docker = matches!(call.args, [exe, verb, ..] if *exe == "docker" && *verb == "ps");
        let tmux = matches!(call.args, [exe, flag, socket, verb, ..]
            if Path::new(exe).file_name().is_some_and(|n| n == "tmux")
                && *flag == "-L" && *socket == tmux::SOCKET
                && (*verb == "list-sessions" || *verb == "capture-pane"));
        if !matches!(call.program, Program::Argv) || !(docker || tmux) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let limit = Duration::from_secs(4);
        let result = self.ports.programs.run(&Call {
            stdin: Stdin::Null,
            timeout: Some(call.timeout.unwrap_or(limit).min(limit)),
            ..*call
        })?;
        // The CLI follows every replica. The dashboard must never fan out from a single row.
        if docker
            && result
                .stdout
                .split(|b| *b == b'\n')
                .filter(|s| !s.trim_ascii().is_empty())
                .nth(1)
                .is_some()
        {
            return Err(io::Error::other("multiple containers matched this service"));
        }
        Ok(result)
    }

    fn stream_until(
        &self,
        call: &Call<'_>,
        stop: &(dyn Fn() -> bool + Sync),
        line: &mut dyn FnMut(&[u8]),
    ) -> io::Result<Ended> {
        if !matches!(call.program, Program::Argv)
            || !matches!(call.args, [exe, verb, ..] if *exe == "docker" && *verb == "logs")
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let done = || (self.ports.cancelled)() || stop();
        if done() {
            return Ok(Ended::Stopped);
        }
        self.ports.programs.stream_until(call, &done, &mut |bytes| {
            line(&bytes[..bytes.len().min(LINE_BYTES + 64)]);
        })
    }
}

/// File and pane follows wait on the provider clock. Bridge cancellation there and at
/// file reads so an idle or continuously growing source cannot strand the worker.
struct FollowHost<'a> {
    reader: &'a Reader<'a>,
    owned: &'a (dyn Fn() -> bool + Sync),
    remaining: &'a AtomicUsize,
    failed: AtomicBool,
}

impl FollowHost<'_> {
    fn stopped(&self) -> bool {
        if (self.reader.ports.cancelled)() {
            self.reader.interrupts.note();
        }
        self.reader.interrupts.pending()
    }

    fn bounded_read(&self, path: &Path, offset: u64, max: usize) -> io::Result<Vec<u8>> {
        if self.stopped() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let remaining = self.remaining.load(Ordering::Relaxed);
        let result = self
            .reader
            .ports
            .host
            .read_from(path, offset, max.min(remaining + 1));
        if let Ok(bytes) = &result
            && self
                .remaining
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                    left.checked_sub(bytes.len())
                })
                .is_ok()
        {
            return result;
        }
        self.failed.store(true, Ordering::Relaxed);
        self.reader.interrupts.note();
        Err(io::Error::other("log unavailable or read limit exceeded"))
    }
}

impl ProviderHost for FollowHost<'_> {
    fn sleep(&self, duration: Duration) {
        if !self.stopped() {
            self.reader.ports.host.sleep(duration);
            self.remaining.store(BACKLOG_BYTES, Ordering::Relaxed);
            if !self.stopped() && !(self.owned)() {
                self.reader.interrupts.note();
            }
        }
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.bounded_read(path, 0, BACKLOG_BYTES + 1)
    }

    fn read_from(&self, path: &Path, offset: u64, max: usize) -> io::Result<Vec<u8>> {
        self.bounded_read(path, offset, max)
    }

    fn is_file(&self, path: &Path) -> bool {
        !self.stopped() && self.reader.ports.host.is_file(path)
    }
    fn file_id(&self, path: &Path) -> Option<FileId> {
        self.reader.ports.host.file_id(path)
    }
    fn list_dir(&self, path: &Path) -> io::Result<Vec<OsString>> {
        self.reader.ports.host.list_dir(path)
    }
    fn is_dir(&self, path: &Path) -> bool {
        self.reader.ports.host.is_dir(path)
    }
    fn is_executable(&self, path: &Path) -> bool {
        self.reader.ports.host.is_executable(path)
    }
    fn is_writable_dir(&self, path: &Path) -> bool {
        self.reader.ports.host.is_writable_dir(path)
    }
    fn working_dir(&self) -> &Path {
        self.reader.ports.host.working_dir()
    }
    fn executable(&self) -> &Path {
        self.reader.ports.host.executable()
    }
    fn exists(&self, path: &Path) -> bool {
        self.reader.ports.host.exists(path)
    }
    fn uid(&self) -> u32 {
        self.reader.ports.host.uid()
    }
    fn pids(&self) -> Vec<u32> {
        self.reader.ports.host.pids()
    }
    fn cmdline(&self, pid: u32) -> Option<Vec<Vec<u8>>> {
        self.reader.ports.host.cmdline(pid)
    }
    fn stat(&self, pid: u32) -> Option<ProcStat> {
        self.reader.ports.host.stat(pid)
    }
    fn now(&self) -> time::OffsetDateTime {
        self.reader.ports.host.now()
    }
    fn monotonic(&self) -> Duration {
        self.reader.ports.host.monotonic()
    }
    fn os(&self) -> &'static str {
        self.reader.ports.host.os()
    }
    fn http_get(&self, _: &str, _: Duration, _: &Proxies) -> Result<u16, HttpError> {
        Err(HttpError::Scheme)
    }
    fn create_dir(&self, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
    fn create_dir_all(&self, _: &Path, _: u32) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
    fn replace(&self, _: &Path, _: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
    fn remove(&self, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
    fn remove_dir_all(&self, _: &Path) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
    fn lock(&self, _: &Path) -> io::Result<LockGuard> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
    fn signal(&self, _: u32, _: Signal) -> Result<(), SignalError> {
        Err(SignalError::NotPermitted)
    }
}
