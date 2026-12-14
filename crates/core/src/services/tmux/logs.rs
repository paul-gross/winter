//! The logs of the tmux provider: a sorted, bounded backlog from each selected service's source, then, with
//! follow, a loop that reads what each source gained every [`FOLLOW_TICK`].
//!
//! A file-mode service's source is the segments the capture writer left, and a pane-mode service's is what the
//! pane shows. Nothing here sends to, signals, or kills a service, a session, or a pane, and no child outlives
//! the call. The caller defers interrupts around the call; the loop ends at the first tick that sees one.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::client::{Ownership, SessionName, TmuxClient, session_name};
use super::declarations::{self, Declarations, LogMode, ServiceDecl};
use super::selection::{ScopeSelection, declared_in, owned_scopes, select_patterns};
use crate::diagnostics;
use crate::pattern_match::is_glob;
use crate::scope_env::WORKSPACE_SCOPE as WORKSPACE;
use crate::services::provider::{
    Closed, Invocation, LogOptions, LogRecord, LogSink, ProviderFailure, Tail,
};

/// How long the follow loop waits between two reads of every source.
pub(crate) const FOLLOW_TICK: Duration = Duration::from_millis(250);

/// The most one tick reads of one file.
const TICK_READ: usize = 1024 * 1024;

const PANE_VISIBLE_ONLY: &str = "warning: following a pane-mode service reads the visible pane only: lines that \
                                 scrolled off are absent from the backlog and from follow";
const PANE_COUNTED: &str = "warning: following a pane-mode service emits the lines past a count: a pane that \
                            scrolled or cleared between two reads loses or repeats lines";

/// Where a service's records come from: the capture modes of a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogSource {
    /// The capture writer's file and its numbered segments.
    File,
    /// What the pane shows.
    Pane,
}

impl LogSource {
    fn of(service: &ServiceDecl) -> Self {
        match service.log {
            LogMode::File => Self::File,
            LogMode::Pane => Self::Pane,
        }
    }
}

/// The end of the call before its sources ran dry.
enum Stop {
    /// The sink answered [`Closed`].
    Closed,
    Failed(ProviderFailure),
}

impl From<Closed> for Stop {
    fn from(_: Closed) -> Self {
        Self::Closed
    }
}

impl From<ProviderFailure> for Stop {
    fn from(failure: ProviderFailure) -> Self {
        Self::Failed(failure)
    }
}

/// One service's source and what follow has read of it.
struct Source {
    scope: usize,
    scope_name: String,
    service: String,
    kind: Kind,
}

enum Kind {
    File {
        path: PathBuf,
        /// The end of what was read, always just past a `"\n"`.
        offset: u64,
    },
    Pane {
        session: SessionName,
        target: String,
        /// Whether the session is this workspace's; a pane of any other is never read.
        owned: bool,
        /// The non-empty lines the last capture had.
        seen: usize,
    },
}

/// Writes the logs of `patterns` to `sink`.
pub(super) fn run(
    call: &mut Invocation<'_, '_>,
    patterns: &[String],
    options: &LogOptions,
    sink: &mut dyn LogSink,
) -> Result<(), ProviderFailure> {
    match flow(call, patterns, options, sink) {
        Ok(()) | Err(Stop::Closed) => Ok(()),
        Err(Stop::Failed(failure)) => Err(failure),
    }
}

fn flow(
    call: &mut Invocation<'_, '_>,
    patterns: &[String],
    options: &LogOptions,
    sink: &mut dyn LogSink,
) -> Result<(), Stop> {
    let declarations = declarations::load(call.files, call.root, call.diagnostics)
        .map_err(|error| error.failure(call.root))?;
    let mut client: Option<TmuxClient<'_>> = None;
    let owned = if patterns.iter().any(|pattern| {
        is_glob(
            pattern
                .split_once('/')
                .map_or(pattern.as_str(), |(scope, _)| scope),
        )
    }) {
        let client = client_of(&mut client, call)?;
        let root = call.files.resolve(call.root).to_string_lossy().into_owned();
        let prefix = prefix_of(&declarations, call)?;
        owned_scopes(&client.sessions()?, &root, &prefix)
    } else {
        Vec::new()
    };
    let selected = select_patterns(&declarations, &owned, patterns, false)?;

    let mut sources = sources(&declarations, &selected, call, &mut client)?;
    if options.follow
        && sources
            .iter()
            .any(|source| matches!(source.kind, Kind::Pane { .. }))
    {
        diagnostics::notice(call.diagnostics.err, PANE_VISIBLE_ONLY);
        diagnostics::notice(call.diagnostics.err, PANE_COUNTED);
    }

    let mut groups: Vec<Vec<LogRecord>> = vec![Vec::new(); selected.len()];
    for source in &mut sources {
        let records = backlog_of(source, call, options, client.as_ref())?;
        groups[source.scope].extend(records);
    }
    if options.follow {
        let all = groups.into_iter().flatten().collect();
        write_backlog(vec![all], options, sink)?;
    } else {
        return write_backlog(groups, options, sink);
    }

    while !call.interrupts.pending() {
        call.host.sleep(FOLLOW_TICK);
        if call.interrupts.pending() {
            break;
        }
        for source in &mut sources {
            tick(source, call, options, client.as_ref(), sink)?;
        }
    }
    Ok(())
}

fn client_of<'c, 'a>(
    client: &'c mut Option<TmuxClient<'a>>,
    call: &Invocation<'a, '_>,
) -> Result<&'c TmuxClient<'a>, ProviderFailure> {
    if client.is_none() {
        *client = Some(TmuxClient::new(call)?);
    }
    Ok(client.as_ref().expect("just built"))
}

/// The session prefix of the workspace: the part of a session name before the `-` and the scope.
pub(super) fn prefix_of(
    declarations: &Declarations,
    call: &Invocation<'_, '_>,
) -> Result<String, ProviderFailure> {
    let name = session_name(declarations, call, "")?;
    Ok(name
        .as_str()
        .strip_suffix('-')
        .unwrap_or(name.as_str())
        .to_owned())
}

/// The sources of every selected service, scope by scope in the order selected.
fn sources<'a>(
    declarations: &Declarations,
    selected: &[ScopeSelection],
    call: &Invocation<'a, '_>,
    client: &mut Option<TmuxClient<'a>>,
) -> Result<Vec<Source>, ProviderFailure> {
    let mut sources = Vec::new();
    for (scope, selection) in selected.iter().enumerate() {
        let root = scope_root(call.root, &selection.scope);
        let mut ownership: Option<(SessionName, bool)> = None;
        for name in &selection.services {
            let service = declared_in(declarations, &selection.scope)
                .iter()
                .find(|service| service.name == *name)
                .expect("a selected service is declared");
            let kind = match LogSource::of(service) {
                LogSource::File => Kind::File {
                    path: root
                        .join(".winter")
                        .join("logs")
                        .join(format!("{name}.log")),
                    offset: 0,
                },
                LogSource::Pane => {
                    if ownership.is_none() {
                        let session = session_name(declarations, call, &selection.scope)?;
                        let held =
                            client_of(client, call)?.ownership(&session, &selection.scope)?;
                        ownership = Some((session, held == Ownership::Owned));
                    }
                    let (session, owned) = ownership.clone().expect("set above");
                    Kind::Pane {
                        session,
                        target: format!("{}.{}", service.target.window, service.target.pane),
                        owned,
                        seen: 0,
                    }
                }
            };
            sources.push(Source {
                scope,
                scope_name: selection.scope.clone(),
                service: name.clone(),
                kind,
            });
        }
    }
    Ok(sources)
}

fn scope_root(root: &Path, scope: &str) -> PathBuf {
    if scope == WORKSPACE {
        root.to_path_buf()
    } else {
        root.join(scope)
    }
}

/// The records a source holds now; the point follow continues from is recorded in the source.
fn backlog_of(
    source: &mut Source,
    call: &mut Invocation<'_, '_>,
    options: &LogOptions,
    client: Option<&TmuxClient<'_>>,
) -> Result<Vec<LogRecord>, ProviderFailure> {
    let (scope, service) = (source.scope_name.clone(), source.service.clone());
    let record = |ts, msg: String| LogRecord {
        ts,
        env: scope.clone(),
        svc: service.clone(),
        msg,
    };
    match &mut source.kind {
        Kind::File { path, offset } => {
            let mut records = Vec::new();
            for segment in segments(call, path) {
                let bytes = read(call, &segment)?;
                records.extend(lines(&bytes).map(|(ts, msg)| record(ts, msg)));
            }
            if call.host.is_file(path) {
                let bytes = read(call, path)?;
                let complete = complete_len(&bytes);
                *offset = complete as u64;
                records.extend(lines(&bytes[..complete]).map(|(ts, msg)| record(ts, msg)));
            }
            Ok(records)
        }
        Kind::Pane {
            session,
            target,
            owned,
            seen,
        } => {
            let Some(captured) = capture(call, client, session, target, *owned, &service)? else {
                return Ok(Vec::new());
            };
            *seen = captured.len();
            let kept = match options.tail {
                Tail::Last(count) => &captured[captured.len().saturating_sub(count as usize)..],
                Tail::All => &captured[..],
            };
            Ok(kept.iter().map(|line| record(None, line.clone())).collect())
        }
    }
}

/// The non-empty lines of the pane; `None`, with a warning, when it cannot be read.
fn capture(
    call: &mut Invocation<'_, '_>,
    client: Option<&TmuxClient<'_>>,
    session: &SessionName,
    target: &str,
    owned: bool,
    service: &str,
) -> Result<Option<Vec<String>>, ProviderFailure> {
    let answer = match (owned, client) {
        (true, Some(client)) => client.capture(session, target).ok(),
        _ => None,
    };
    let Some(text) = answer else {
        let line = format!(
            "warning: {service}: pane {target} of session {} cannot be read: no session of this workspace \
             owns it, or its capture failed",
            session.as_str()
        );
        diagnostics::notice(call.diagnostics.err, &line);
        return Ok(None);
    };
    Ok(Some(
        text.lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
    ))
}

/// The closed segments of the file, oldest first: `<file>.<n>` for the highest `n` found down to 1.
fn segments(call: &Invocation<'_, '_>, path: &Path) -> Vec<PathBuf> {
    let numbered = |n: u32| {
        let mut name: OsString = path.as_os_str().to_owned();
        name.push(format!(".{n}"));
        PathBuf::from(name)
    };
    let mut found = Vec::new();
    let mut n = 1;
    while call.host.is_file(&numbered(n)) {
        found.push(numbered(n));
        n += 1;
    }
    found.reverse();
    found
}

fn read(call: &Invocation<'_, '_>, path: &Path) -> Result<Vec<u8>, ProviderFailure> {
    call.host
        .read(path)
        .map_err(|error| unreadable(path, &error))
}

fn unreadable(path: &Path, error: &io::Error) -> ProviderFailure {
    ProviderFailure {
        kind: crate::services::provider::ProviderFailureKind::Other,
        exit: 1,
        message: format!("{}: cannot be read: {error}", path.display()),
    }
}

/// The length of `bytes` up to and including its last `"\n"`.
fn complete_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1)
}

/// The records of text: each non-empty line, split at `"\n"`, its time before the first TAB when that parses.
fn lines(bytes: &[u8]) -> impl Iterator<Item = (Option<OffsetDateTime>, String)> + '_ {
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let text = String::from_utf8_lossy(line);
            if let Some((head, rest)) = text.split_once('\t')
                && let Ok(ts) = OffsetDateTime::parse(head, &Rfc3339)
            {
                return (Some(ts), rest.to_owned());
            }
            (None, text.into_owned())
        })
}

/// Sorts, bounds, tails, and writes each group in turn.
fn write_backlog(
    groups: Vec<Vec<LogRecord>>,
    options: &LogOptions,
    sink: &mut dyn LogSink,
) -> Result<(), Stop> {
    for mut records in groups {
        records.sort_by_key(|record| record.ts);
        records.retain(|record| within(record, options));
        if let Tail::Last(count) = options.tail {
            let drop = records.len().saturating_sub(count as usize);
            records.drain(..drop);
        }
        for record in records {
            sink.record(record)?;
        }
    }
    Ok(())
}

/// Whether `since` and `until` keep the record; a record with no time is always kept.
fn within(record: &LogRecord, options: &LogOptions) -> bool {
    let Some(ts) = record.ts else { return true };
    options.since.is_none_or(|since| since <= ts) && options.until.is_none_or(|until| ts <= until)
}

/// One tick of one source: what it gained since the last, written.
fn tick(
    source: &mut Source,
    call: &mut Invocation<'_, '_>,
    options: &LogOptions,
    client: Option<&TmuxClient<'_>>,
    sink: &mut dyn LogSink,
) -> Result<(), Stop> {
    let (scope, service) = (source.scope_name.clone(), source.service.clone());
    let mut emit = |ts, msg: String| {
        let record = LogRecord {
            ts,
            env: scope.clone(),
            svc: service.clone(),
            msg,
        };
        if within(&record, options) {
            sink.record(record)
        } else {
            Ok(())
        }
    };
    match &mut source.kind {
        Kind::File { path, offset } => {
            let Some(id) = call.host.file_id(path) else {
                return Ok(());
            };
            if id.len < *offset {
                *offset = 0;
                let line = format!(
                    "warning: {}: rotated or truncated: lines written since the last read may be missed",
                    path.display()
                );
                diagnostics::notice(call.diagnostics.err, &line);
            }
            let bytes = match call.host.read_from(path, *offset, TICK_READ) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(unreadable(path, &error).into()),
            };
            // A full read with no "\n" is one line longer than the cap: the contract passes it on, cut there. The
            // cut backs off to a character boundary so no character is split between two records.
            let taken = match complete_len(&bytes) {
                0 if bytes.len() >= TICK_READ => match std::str::from_utf8(&bytes) {
                    Ok(_) => bytes.len(),
                    Err(error) if error.valid_up_to() > 0 => error.valid_up_to(),
                    Err(_) => bytes.len(),
                },
                taken => taken,
            };
            *offset += taken as u64;
            for (ts, msg) in lines(&bytes[..taken]) {
                emit(ts, msg)?;
            }
        }
        Kind::Pane {
            session,
            target,
            owned,
            seen,
        } => {
            if !*owned {
                return Ok(());
            }
            let Some(text) = client.and_then(|client| client.capture(session, target).ok()) else {
                return Ok(());
            };
            let captured: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
            for line in captured.iter().skip(*seen) {
                emit(None, (*line).to_owned())?;
            }
            *seen = captured.len();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::{Call, Exit, Finished, RunPrograms};
    use crate::services::host::{MemoryHost, ProviderHost};
    use crate::services::provider::ServiceProvider;
    use crate::services::tmux::Tmux;

    const CONFIG: &str = "/ws/.winter/config/service-tmux/config.toml";
    const API: &str = "/ws/alpha/.winter/logs/api.log";

    /// Answers each program call from a queue, and records its arguments.
    #[derive(Default)]
    struct Recording {
        calls: Mutex<Vec<Vec<String>>>,
        answers: Mutex<std::collections::VecDeque<String>>,
    }

    impl RunPrograms for Recording {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let words = call
                .args
                .iter()
                .map(|word| word.to_string_lossy().into_owned())
                .collect();
            self.calls.lock().unwrap().push(words);
            let stdout = self.answers.lock().unwrap().pop_front().unwrap_or_default();
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: stdout.into_bytes(),
                stderr: Vec::new(),
            })
        }
    }

    /// Collects records; answers `Closed` once `room` of them are taken.
    struct Collect {
        records: Vec<LogRecord>,
        room: usize,
    }

    impl Collect {
        fn new() -> Self {
            Self {
                records: Vec::new(),
                room: usize::MAX,
            }
        }

        fn messages(&self) -> Vec<&str> {
            self.records
                .iter()
                .map(|record| record.msg.as_str())
                .collect()
        }
    }

    impl LogSink for Collect {
        fn record(&mut self, record: LogRecord) -> Result<(), Closed> {
            if self.records.len() >= self.room {
                return Err(Closed);
            }
            self.records.push(record);
            Ok(())
        }
    }

    struct Rig {
        host: Arc<MemoryHost>,
        interrupts: Arc<Interrupts>,
        programs: Recording,
        files: MemoryFiles,
        err: Vec<u8>,
    }

    impl Rig {
        fn declaring(services: &str) -> Self {
            let host = MemoryHost::default();
            host.state
                .lock()
                .unwrap()
                .executable
                .insert("/usr/bin/tmux".into());
            let files = MemoryFiles::default().with(CONFIG, services.as_bytes());
            Self {
                host: Arc::new(host),
                interrupts: Arc::new(Interrupts::new()),
                programs: Recording::default(),
                files,
                err: Vec::new(),
            }
        }

        fn files() -> Self {
            Self::declaring("[[service]]\nname = \"api\"\ntarget = \"0.0\"\nscope = \"project\"\n")
        }

        fn panes() -> Self {
            Self::declaring(
                "[[service]]\nname = \"api\"\ntarget = \"0.1\"\nscope = \"project\"\nlog = \"pane\"\n",
            )
        }

        fn put(&self, path: &str, text: &str) {
            put(&self.host, path, text);
        }

        /// Interrupts at the `n`th sleep, after `each` ran at every sleep before it.
        fn stopping_at(&self, n: usize, each: impl Fn(usize) + Send + Sync + 'static) {
            let (interrupts, slept) = (self.interrupts.clone(), AtomicUsize::new(0));
            self.host.set_on_sleep(move || {
                let at = slept.fetch_add(1, Ordering::SeqCst) + 1;
                if at >= n {
                    interrupts.note();
                } else {
                    each(at);
                }
            });
        }

        fn logs(
            &mut self,
            options: &LogOptions,
            sink: &mut dyn LogSink,
        ) -> Result<(), ProviderFailure> {
            let snapshot = ProcessEnv::from_vars([("PATH".into(), "/usr/bin".into())]);
            let mut diagnostics = Diagnostics {
                err: &mut self.err,
                log: Log::DEFAULT,
            };
            let mut call = Invocation {
                root: Path::new("/ws"),
                service_prefix: "acme",
                ports_per_env: 10,
                snapshot: &snapshot,
                files: &self.files,
                host: &*self.host,
                programs: &self.programs,
                interrupts: &self.interrupts,
                diagnostics: &mut diagnostics,
            };
            Tmux.logs(&mut call, &["alpha/api".to_owned()], options, sink)
        }

        fn warnings(&self) -> String {
            String::from_utf8_lossy(&self.err).into_owned()
        }

        fn tmux_words(&self) -> Vec<String> {
            self.programs
                .calls
                .lock()
                .unwrap()
                .iter()
                .map(|words| words[3].clone())
                .collect()
        }
    }

    fn put(host: &MemoryHost, path: &str, text: &str) {
        let path = Path::new(path);
        host.create_dir_all(path.parent().unwrap(), 0o777).unwrap();
        host.replace(path, text.as_bytes()).unwrap();
    }

    fn append(host: &MemoryHost, path: &str, text: &str) {
        let mut bytes = host.read(Path::new(path)).unwrap();
        bytes.extend_from_slice(text.as_bytes());
        put(host, path, &String::from_utf8(bytes).unwrap());
    }

    fn backlog(tail: Tail) -> LogOptions {
        LogOptions {
            tail,
            since: None,
            until: None,
            follow: false,
            timestamps: false,
        }
    }

    fn following() -> LogOptions {
        LogOptions {
            follow: true,
            ..backlog(Tail::All)
        }
    }

    fn at(text: &str) -> OffsetDateTime {
        OffsetDateTime::parse(text, &Rfc3339).expect("a time")
    }

    const OWNED: &str = "acme-alpha\t/ws\talpha\n";

    #[test]
    fn segments_read_oldest_first_and_the_active_file_holds_back_an_unterminated_line() {
        let mut rig = Rig::files();
        rig.put(&format!("{API}.2"), "one\ntwo\n");
        rig.put(&format!("{API}.1"), "three\n");
        rig.put(API, "four\nfive");
        let mut sink = Collect::new();

        rig.logs(&backlog(Tail::All), &mut sink).expect("logs");

        assert_eq!(sink.messages(), ["one", "two", "three", "four"]);
        assert_eq!(sink.records[0].env, "alpha");
        assert_eq!(sink.records[0].svc, "api");
        assert_eq!(rig.warnings(), "");
    }

    #[test]
    fn a_line_has_its_time_before_the_first_tab_and_keeps_its_text_otherwise() {
        let mut rig = Rig::files();
        rig.put(
            API,
            "2026-01-02T03:04:05.000006Z\tready\nplain\nnot-a-time\tx\n\n2026-01-02T03:04:05Z no tab\n",
        );
        let mut sink = Collect::new();

        rig.logs(&backlog(Tail::All), &mut sink).expect("logs");

        let seen: Vec<_> = sink
            .records
            .iter()
            .map(|r| (r.ts, r.msg.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                (None, "plain"),
                (None, "not-a-time\tx"),
                (None, "2026-01-02T03:04:05Z no tab"),
                (Some(at("2026-01-02T03:04:05.000006Z")), "ready"),
            ]
        );
    }

    #[test]
    fn an_absent_file_gives_nothing() {
        let mut rig = Rig::files();
        let mut sink = Collect::new();
        rig.logs(&backlog(Tail::All), &mut sink).expect("logs");
        assert!(sink.records.is_empty());
        assert_eq!(rig.warnings(), "");
    }

    #[test]
    fn the_backlog_sorts_by_time_with_untimed_records_first() {
        let mut rig = Rig::files();
        rig.put(
            API,
            "2026-01-02T00:00:02Z\tlate\nuntimed\n2026-01-02T00:00:01Z\tearly\n",
        );
        let mut sink = Collect::new();
        rig.logs(&backlog(Tail::All), &mut sink).expect("logs");
        assert_eq!(sink.messages(), ["untimed", "early", "late"]);
    }

    #[test]
    fn since_and_until_keep_a_record_without_a_time() {
        let mut rig = Rig::files();
        rig.put(
            API,
            "2026-01-02T00:00:01Z\tbefore\nuntimed\n2026-01-02T00:00:02Z\tinside\n2026-01-02T00:00:03Z\tafter\n",
        );
        let mut sink = Collect::new();
        let options = LogOptions {
            since: Some(at("2026-01-02T00:00:02Z")),
            until: Some(at("2026-01-02T00:00:02Z")),
            ..backlog(Tail::All)
        };
        rig.logs(&options, &mut sink).expect("logs");
        assert_eq!(sink.messages(), ["untimed", "inside"]);
    }

    #[test]
    fn a_tail_keeps_the_last_records() {
        let mut rig = Rig::files();
        rig.put(API, "a\nb\nc\nd\n");
        let mut sink = Collect::new();
        rig.logs(&backlog(Tail::Last(2)), &mut sink).expect("logs");
        assert_eq!(sink.messages(), ["c", "d"]);
    }

    #[test]
    fn an_owned_pane_gives_its_non_empty_lines_and_a_tail_keeps_the_last() {
        let mut rig = Rig::panes();
        rig.programs
            .answers
            .lock()
            .unwrap()
            .extend([OWNED.to_owned(), "a\n\nb\nc\n".to_owned()]);
        let mut sink = Collect::new();

        rig.logs(&backlog(Tail::Last(2)), &mut sink).expect("logs");

        assert_eq!(sink.messages(), ["b", "c"]);
        assert!(sink.records.iter().all(|record| record.ts.is_none()));
        assert_eq!(rig.tmux_words(), ["list-sessions", "capture-pane"]);
        assert_eq!(rig.warnings(), "");
    }

    #[test]
    fn a_session_not_owned_is_one_warning_and_no_record() {
        let mut rig = Rig::panes();
        rig.programs
            .answers
            .lock()
            .unwrap()
            .push_back("acme-alpha\t/elsewhere\talpha\n".to_owned());
        let mut sink = Collect::new();

        rig.logs(&backlog(Tail::All), &mut sink).expect("logs");

        assert!(sink.records.is_empty());
        let warnings = rig.warnings();
        assert_eq!(warnings.lines().count(), 1, "{warnings}");
        assert!(
            warnings.contains("api") && warnings.contains("0.1"),
            "{warnings}"
        );
        assert_eq!(rig.tmux_words(), ["list-sessions"]);
    }

    #[test]
    fn appended_lines_are_written_on_the_next_tick() {
        let mut rig = Rig::files();
        rig.put(API, "old\n");
        let host = rig.host.clone();
        rig.stopping_at(3, move |at| append(&host, API, &format!("new{at}\n")));
        let mut sink = Collect::new();

        rig.logs(&following(), &mut sink).expect("logs");

        assert_eq!(sink.messages(), ["old", "new1", "new2"]);
    }

    #[test]
    fn a_partial_line_waits_for_its_newline() {
        let mut rig = Rig::files();
        rig.put(API, "old\npart");
        let host = rig.host.clone();
        rig.stopping_at(3, move |at| {
            append(&host, API, if at == 1 { "ial" } else { "\n" });
        });
        let mut sink = Collect::new();

        rig.logs(&following(), &mut sink).expect("logs");

        assert_eq!(sink.messages(), ["old", "partial"]);
    }

    #[test]
    fn a_shorter_file_resets_with_one_warning_naming_it() {
        let mut rig = Rig::files();
        rig.put(API, "a long first line\n");
        let host = rig.host.clone();
        rig.stopping_at(2, move |_| put(&host, API, "short\n"));
        let mut sink = Collect::new();

        rig.logs(&following(), &mut sink).expect("logs");

        assert_eq!(sink.messages(), ["a long first line", "short"]);
        let warnings = rig.warnings();
        assert_eq!(warnings.lines().count(), 1, "{warnings}");
        assert!(warnings.contains(API), "{warnings}");
    }

    #[test]
    fn a_tick_reads_at_most_one_mebibyte_per_service() {
        let mut rig = Rig::files();
        rig.put(API, "");
        let host = rig.host.clone();
        rig.stopping_at(2, move |_| put(&host, API, &"ab\n".repeat(400_000)));
        let mut sink = Collect::new();

        rig.logs(&following(), &mut sink).expect("logs");

        // 1 MiB is not a multiple of three: the tick is cut after the last line it holds whole.
        assert_eq!(sink.records.len(), 349_525);
    }

    #[test]
    fn a_line_over_the_cap_is_passed_on_cut_at_a_character_boundary() {
        let mut rig = Rig::files();
        rig.put(API, "");
        let host = rig.host.clone();
        // 3-byte characters: 1 MiB is not a multiple of three, so the cut backs off to a boundary.
        rig.stopping_at(2, move |_| put(&host, API, &"é€".repeat(300_000)));
        let mut sink = Collect::new();

        rig.logs(&following(), &mut sink).expect("logs");

        assert_eq!(sink.records.len(), 1);
        assert!(!sink.records[0].msg.contains('\u{FFFD}'));
        assert!(sink.records[0].msg.len() <= TICK_READ);
    }

    #[test]
    fn a_pane_writes_its_new_lines_once_and_follow_start_warns_of_the_limits() {
        let mut rig = Rig::panes();
        rig.programs.answers.lock().unwrap().extend([
            OWNED.to_owned(),
            "a\nb\n".to_owned(),
            "a\nb\nc\n".to_owned(),
            "a\nb\nc\n".to_owned(),
        ]);
        rig.stopping_at(3, |_| {});
        let mut sink = Collect::new();

        rig.logs(&following(), &mut sink).expect("logs");

        assert_eq!(sink.messages(), ["a", "b", "c"]);
        let warnings = rig.warnings();
        assert_eq!(warnings.lines().count(), 2, "{warnings}");
        assert!(
            warnings.contains("visible pane") && warnings.contains("count"),
            "{warnings}"
        );
    }

    #[test]
    fn a_pending_interrupt_ends_the_loop_within_one_tick() {
        let mut rig = Rig::files();
        rig.put(API, "a\n");
        rig.interrupts.note();
        let mut sink = Collect::new();

        rig.logs(&following(), &mut sink)
            .expect("pending interrupt ends Ok");

        assert_eq!(sink.messages(), ["a"]);
        assert!(rig.host.monotonic() <= FOLLOW_TICK);
    }

    #[test]
    fn a_closed_sink_ends_the_loop_ok_and_nothing_is_sent_signalled_or_killed() {
        let mut rig = Rig::panes();
        rig.programs.answers.lock().unwrap().extend([
            OWNED.to_owned(),
            "a\n".to_owned(),
            "a\nb\n".to_owned(),
        ]);
        let mut sink = Collect {
            records: Vec::new(),
            room: 1,
        };

        rig.logs(&following(), &mut sink)
            .expect("a closed sink ends Ok");

        assert_eq!(sink.messages(), ["a"]);
        assert!(
            rig.tmux_words()
                .iter()
                .all(|word| word == "list-sessions" || word == "capture-pane")
        );
        assert!(rig.host.state.lock().unwrap().signals.is_empty());
    }
}
