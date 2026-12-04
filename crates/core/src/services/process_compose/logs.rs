//! The process-compose provider's `logs`: the services a pattern selects, the read of a log line, the cursor
//! that reads a file's complete lines, the backlog written to the sink, and the fair rounds of follow.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use time::OffsetDateTime;

use super::declarations;
use super::instance::{self, PcScope};
use super::lifecycle::{PcFailure, group_scopes};
use super::status::parse_time;
use crate::diagnostics;
use crate::pattern_match::fnmatchcase;
use crate::scope_env::WORKSPACE_SCOPE;
use crate::services::host::ProviderHost;
use crate::services::provider::{Invocation, LogOptions, LogRecord, LogSink, Tail};

/// The bytes one poll reads at first; a longer line is read whole by doubling the read.
pub(crate) const READ_BYTES: usize = 65_536;

/// One followed file. Identity is what a later read compares to tell an append from a truncation or a
/// replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cursor {
    pub scope: String,
    pub service: String,
    pub path: PathBuf,
    /// Bytes consumed: always just after a `\n`.
    pub offset: u64,
    /// `None` while the file is absent.
    pub identity: Option<FileIdentity>,
}

/// The device and inode of a followed file, and its first complete line, `\n` included, once one has been read
/// from offset 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
    pub first_line: Option<Vec<u8>>,
}

/// Reads the complete lines of the cursor's file from its offset, each without its `\n` and decoded as UTF-8
/// with invalid sequences replaced, and moves the cursor past them; a trailing part with no `\n` stays unread.
///
/// A file that is absent yields no lines and leaves the cursor at offset 0 with no identity. A file replaced by
/// a new inode, shorter than the offset, or whose first line no longer matches is read again from 0. Any other
/// read failure is the error, and leaves the cursor as it was.
pub(crate) fn poll(
    host: &dyn ProviderHost,
    cursor: &mut Cursor,
    max_bytes: usize,
) -> io::Result<Vec<String>> {
    match read_complete(host, cursor, max_bytes) {
        Ok(Some((offset, identity, consumed))) => {
            cursor.offset = offset;
            cursor.identity = Some(identity);
            let Some(body) = consumed.strip_suffix(b"\n") else {
                return Ok(Vec::new());
            };
            Ok(body
                .split(|&byte| byte == b'\n')
                .map(|line| String::from_utf8_lossy(line).into_owned())
                .collect())
        }
        Ok(None) => absent(cursor),
        Err(error) if error.kind() == io::ErrorKind::NotFound => absent(cursor),
        Err(error) => Err(error),
    }
}

fn absent(cursor: &mut Cursor) -> io::Result<Vec<String>> {
    cursor.offset = 0;
    cursor.identity = None;
    Ok(Vec::new())
}

/// The cursor's next offset and identity and the complete lines read, or `None` for an absent file; the cursor
/// itself is not changed.
fn read_complete(
    host: &dyn ProviderHost,
    cursor: &Cursor,
    max_bytes: usize,
) -> io::Result<Option<(u64, FileIdentity, Vec<u8>)>> {
    let path = &cursor.path;
    let Some(id) = host.file_id(path) else {
        return Ok(None);
    };
    let fresh = || FileIdentity {
        dev: id.dev,
        ino: id.ino,
        first_line: None,
    };
    let (offset, mut identity) = match &cursor.identity {
        None => (cursor.offset, fresh()),
        Some(known) => {
            let reset = (known.dev, known.ino) != (id.dev, id.ino)
                || id.len < cursor.offset
                || match &known.first_line {
                    Some(first) => host.read_from(path, 0, first.len())? != *first,
                    None => false,
                };
            if reset {
                (0, fresh())
            } else {
                (cursor.offset, known.clone())
            }
        }
    };
    let mut max = max_bytes.max(1);
    let read = loop {
        let read = host.read_from(path, offset, max)?;
        if read.len() < max || read.contains(&b'\n') {
            break read;
        }
        max = max.saturating_mul(2);
    };
    let complete = read
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |last| last + 1);
    let mut consumed = read;
    consumed.truncate(complete);
    if identity.first_line.is_none()
        && offset == 0
        && let Some(end) = consumed.iter().position(|&byte| byte == b'\n')
    {
        identity.first_line = Some(consumed[..=end].to_vec());
    }
    Ok(Some((offset + complete as u64, identity, consumed)))
}

/// Reads one log line as its time and message: a JSON object gives its `message` and `time`, any other line is
/// its own untimed message, and a blank message is dropped.
pub(crate) fn read_line(line: &str) -> Option<(Option<OffsetDateTime>, String)> {
    if let Ok(serde_json::Value::Object(object)) = serde_json::from_str(line) {
        let message = object
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let message = message.strip_suffix('\n').unwrap_or(message);
        let message = message.strip_suffix('\r').unwrap_or(message);
        if message.trim().is_empty() {
            return None;
        }
        let ts = object
            .get("time")
            .and_then(serde_json::Value::as_str)
            .and_then(parse_time);
        return Some((ts, message.to_owned()));
    }
    (!line.trim().is_empty()).then(|| (None, line.to_owned()))
}

/// How long a follow round that wrote no line waits before the next.
const IDLE: Duration = Duration::from_millis(250);

/// The longest one sleep of an idle wait, so that an interrupt is seen within it.
const IDLE_SLICE: Duration = Duration::from_millis(100);

/// One selected scope: the globs that select its services, and a cursor per selected service, sorted by service.
struct Selected {
    scope: PcScope,
    declared: Vec<String>,
    globs: Vec<String>,
    cursors: BTreeMap<String, Cursor>,
}

impl Selected {
    /// Adds a cursor at offset 0 for each service the globs select that has none yet: a declared service, or the
    /// stem of a log file the directory holds now.
    fn relist(&mut self, call: &mut Invocation<'_, '_>, warned: &mut BTreeSet<PathBuf>) {
        let mut services: BTreeSet<String> = self.declared.iter().cloned().collect();
        services.extend(log_stems(call, &self.scope, warned));
        for service in services {
            if self.cursors.contains_key(&service)
                || !self.globs.iter().any(|glob| fnmatchcase(&service, glob))
            {
                continue;
            }
            let cursor = Cursor {
                scope: self.scope.name.clone(),
                path: self.scope.log_path(&service),
                service: service.clone(),
                offset: 0,
                identity: None,
            };
            self.cursors.insert(service, cursor);
        }
    }
}

/// Writes the backlog of the services the patterns select, scope by scope in the order first given; with
/// `options.follow`, then follows every selected service of every selected scope until an interrupt or a closed
/// sink. Reads only: it calls no supervisor, takes no lock, starts no process, and writes nothing but warnings,
/// one per unreadable path.
pub(crate) fn logs(
    call: &mut Invocation<'_, '_>,
    patterns: &[String],
    options: &LogOptions,
    sink: &mut dyn LogSink,
) -> Result<(), PcFailure> {
    let scopes = group_scopes(patterns, "logs")?;
    instance::presence(call.snapshot, call.root, call.host)?;
    let declarations =
        declarations::load(call.files, call.root, call.diagnostics).map_err(|error| {
            PcFailure::Declarations {
                root: call.root.to_path_buf(),
                error,
            }
        })?;
    let mut warned = BTreeSet::new();
    let mut selected = Vec::new();
    for (name, globs) in scopes {
        let declared = if name == WORKSPACE_SCOPE {
            &declarations.workspace_services
        } else {
            &declarations.services
        };
        let mut scope = Selected {
            scope: PcScope::of(call.root, &name),
            declared: declared
                .iter()
                .map(|service| service.name.clone())
                .collect(),
            globs,
            cursors: BTreeMap::new(),
        };
        scope.relist(call, &mut warned);
        let mut records = Vec::new();
        for cursor in scope.cursors.values_mut() {
            records.extend(backlog(call, cursor, options, &mut warned));
        }
        records.sort_by_key(|record| record.ts);
        for record in records {
            if sink.record(record).is_err() {
                return Ok(());
            }
        }
        selected.push(scope);
    }
    if options.follow {
        follow(call, &mut selected, options, sink, &mut warned);
    }
    Ok(())
}

/// Runs rounds until an interrupt or a closed sink. Each round re-lists every scope's log directory, then polls
/// every cursor once, in (scope first-seen, service sorted) order, at most [`READ_BYTES`] beyond one longer
/// line, and writes each line within the bounds at once; the tail is not applied. A round that wrote no line
/// waits [`IDLE`].
fn follow(
    call: &mut Invocation<'_, '_>,
    selected: &mut [Selected],
    options: &LogOptions,
    sink: &mut dyn LogSink,
    warned: &mut BTreeSet<PathBuf>,
) {
    loop {
        let mut wrote = false;
        for scope in selected.iter_mut() {
            if call.interrupts.pending() {
                return;
            }
            scope.relist(call, warned);
            for cursor in scope.cursors.values_mut() {
                if call.interrupts.pending() {
                    return;
                }
                let lines = match poll(call.host, cursor, READ_BYTES) {
                    Ok(lines) => lines,
                    Err(error) => {
                        warn_unreadable(call, warned, &cursor.path, &error);
                        continue;
                    }
                };
                for record in records_of(cursor, &lines, options) {
                    if sink.record(record).is_err() {
                        return;
                    }
                    wrote = true;
                }
            }
        }
        if !wrote && idle(call) {
            return;
        }
    }
}

/// Sleeps [`IDLE`] in slices of at most [`IDLE_SLICE`]; answers whether an interrupt was noted, which ends the
/// wait at the next slice.
fn idle(call: &Invocation<'_, '_>) -> bool {
    let mut left = IDLE;
    while !left.is_zero() {
        if call.interrupts.pending() {
            return true;
        }
        let slice = left.min(IDLE_SLICE);
        call.host.sleep(slice);
        left -= slice;
    }
    call.interrupts.pending()
}

/// The stems of the regular `*.log` files in the scope's log directory; an unreadable directory is warned and
/// yields none.
fn log_stems(
    call: &mut Invocation<'_, '_>,
    scope: &PcScope,
    warned: &mut BTreeSet<PathBuf>,
) -> Vec<String> {
    let directory = scope.log_dir();
    let entries = match call.host.list_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            warn_unreadable(call, warned, &directory, &error);
            Vec::new()
        }
    };
    entries
        .iter()
        .filter_map(|entry| entry.to_str()?.strip_suffix(".log"))
        .filter(|stem| !stem.is_empty())
        .filter(|stem| call.host.is_file(&scope.log_path(stem)))
        .map(str::to_owned)
        .collect()
}

/// Every complete line of the cursor's file within the bounds, then its tail, leaving the cursor where the
/// backlog ended; an unreadable file is warned and yields none.
fn backlog(
    call: &mut Invocation<'_, '_>,
    cursor: &mut Cursor,
    options: &LogOptions,
    warned: &mut BTreeSet<PathBuf>,
) -> Vec<LogRecord> {
    let mut records = Vec::new();
    loop {
        let lines = match poll(call.host, cursor, READ_BYTES) {
            Ok(lines) => lines,
            Err(error) => {
                warn_unreadable(call, warned, &cursor.path, &error);
                return Vec::new();
            }
        };
        if lines.is_empty() {
            break;
        }
        records.extend(records_of(cursor, &lines, options));
    }
    if let Tail::Last(count) = options.tail {
        let count = usize::try_from(count).unwrap_or(usize::MAX);
        records.drain(..records.len().saturating_sub(count));
    }
    records
}

/// The records of `lines` read from the cursor's file, those within the bounds.
fn records_of<'l>(
    cursor: &'l Cursor,
    lines: &'l [String],
    options: &'l LogOptions,
) -> impl Iterator<Item = LogRecord> + 'l {
    lines
        .iter()
        .filter_map(|line| read_line(line))
        .filter(|(ts, _)| within(*ts, options))
        .map(|(ts, msg)| LogRecord {
            ts,
            env: cursor.scope.clone(),
            svc: cursor.service.clone(),
            msg,
        })
}

/// Whether an untimed record, or a timed one inside both inclusive bounds.
fn within(ts: Option<OffsetDateTime>, options: &LogOptions) -> bool {
    ts.is_none_or(|ts| {
        options.since.is_none_or(|since| since <= ts)
            && options.until.is_none_or(|until| ts <= until)
    })
}

/// Warns that `path` cannot be read, once per path for the whole action.
fn warn_unreadable(
    call: &mut Invocation<'_, '_>,
    warned: &mut BTreeSet<PathBuf>,
    path: &Path,
    error: &io::Error,
) {
    if !warned.insert(path.to_path_buf()) {
        return;
    }
    diagnostics::notice(
        call.diagnostics.err,
        &format!("warning: cannot read {}: {error}", path.display()),
    );
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use time::OffsetDateTime;
    use time::format_description::well_known::Rfc3339;

    use super::{Cursor, FileIdentity, poll, read_line};
    use crate::services::host::{MemoryHost, ProviderHost};

    const DIR: &str = "/logs";
    const FILE: &str = "/logs/api.log";

    fn host() -> MemoryHost {
        let host = MemoryHost::default();
        host.create_dir_all(Path::new(DIR), 0o700).expect("dir");
        host
    }

    fn cursor() -> Cursor {
        Cursor {
            scope: "alpha".into(),
            service: "api".into(),
            path: PathBuf::from(FILE),
            offset: 0,
            identity: None,
        }
    }

    fn put(host: &MemoryHost, text: &[u8]) {
        host.replace(Path::new(FILE), text).expect("file");
    }

    fn polled(host: &MemoryHost, cursor: &mut Cursor) -> Vec<String> {
        poll(host, cursor, 16).expect("poll")
    }

    #[test]
    fn a_json_line_gives_its_message_without_one_newline_and_one_return_and_its_time() {
        assert_eq!(
            read_line(r#"{"message":"x\r\n","time":"2026-01-02T03:04:05Z"}"#),
            Some((
                Some(OffsetDateTime::parse("2026-01-02T03:04:05Z", &Rfc3339).expect("time")),
                "x".to_owned()
            ))
        );
        assert_eq!(
            read_line(r#"{"message":"x\n\n"}"#),
            Some((None, "x\n".to_owned()))
        );
        assert_eq!(
            read_line(r#"{"message":"x","time":"later"}"#),
            Some((None, "x".to_owned()))
        );
    }

    #[test]
    fn an_empty_or_missing_message_and_a_blank_line_are_dropped() {
        assert_eq!(read_line(r#"{"message":""}"#), None);
        assert_eq!(read_line(r#"{"message":" \r\n"}"#), None);
        assert_eq!(read_line(r#"{"message":7,"time":"2026-01-02"}"#), None);
        assert_eq!(read_line(""), None);
        assert_eq!(read_line("  \t\r"), None);
    }

    #[test]
    fn any_other_line_is_kept_as_read_with_no_time() {
        assert_eq!(read_line("plain\r"), Some((None, "plain\r".to_owned())));
        assert_eq!(read_line("[1, 2]"), Some((None, "[1, 2]".to_owned())));
        assert_eq!(read_line("{broken"), Some((None, "{broken".to_owned())));
    }

    #[test]
    fn invalid_utf8_is_replaced_not_dropped() {
        let host = host();
        put(&host, b"a\xffb\n");
        let lines = polled(&host, &mut cursor());
        assert_eq!(lines, ["a\u{fffd}b"]);
        assert_eq!(read_line(&lines[0]), Some((None, "a\u{fffd}b".to_owned())));
    }

    #[test]
    fn a_trailing_partial_line_is_read_once_it_is_terminated() {
        let host = host();
        put(&host, b"one\ntw");
        let mut cursor = cursor();
        assert_eq!(polled(&host, &mut cursor), ["one"]);
        assert_eq!(cursor.offset, 4);
        assert!(polled(&host, &mut cursor).is_empty());
        host.rewrite(Path::new(FILE), b"one\ntwo\n");
        assert_eq!(polled(&host, &mut cursor), ["two"]);
        assert_eq!(cursor.offset, 8);
    }

    #[test]
    fn a_line_longer_than_the_read_is_read_whole() {
        let host = host();
        let long = vec![b'x'; 200_000];
        let mut text = long.clone();
        text.extend_from_slice(b"\nnext\n");
        put(&host, &text);
        let mut cursor = cursor();
        let lines = poll(&host, &mut cursor, super::READ_BYTES).expect("poll");
        assert_eq!(
            lines,
            [String::from_utf8(long).expect("ascii"), "next".to_owned()]
        );
        assert_eq!(cursor.offset, text.len() as u64);
    }

    #[test]
    fn an_absent_file_yields_nothing_and_no_identity() {
        let host = host();
        let mut cursor = Cursor {
            offset: 9,
            ..cursor()
        };
        assert!(polled(&host, &mut cursor).is_empty());
        assert_eq!((cursor.offset, cursor.identity), (0, None));
    }

    #[test]
    fn the_first_complete_line_from_offset_0_is_the_first_line() {
        let host = host();
        put(&host, b"head\nbody\n");
        let mut cursor = cursor();
        polled(&host, &mut cursor);
        let identity = cursor.identity.expect("identity");
        assert_eq!(identity.first_line.as_deref(), Some(&b"head\n"[..]));
    }

    #[test]
    fn an_appended_file_continues_from_the_offset() {
        let host = host();
        put(&host, b"a\n");
        let mut cursor = cursor();
        assert_eq!(polled(&host, &mut cursor), ["a"]);
        host.rewrite(Path::new(FILE), b"a\nb\n");
        assert_eq!(polled(&host, &mut cursor), ["b"]);
    }

    #[test]
    fn a_file_truncated_and_rewritten_past_the_offset_is_read_from_0() {
        let host = host();
        put(&host, b"first\n");
        let mut cursor = cursor();
        assert_eq!(polled(&host, &mut cursor), ["first"]);
        let ino = cursor.identity.as_ref().expect("identity").ino;
        host.rewrite(Path::new(FILE), b"again\nmore\n");
        assert_eq!(polled(&host, &mut cursor), ["again", "more"]);
        let identity = cursor.identity.expect("identity");
        assert_eq!(identity.ino, ino);
        assert_eq!(identity.first_line.as_deref(), Some(&b"again\n"[..]));
    }

    #[test]
    fn a_file_shorter_than_the_offset_is_read_from_0() {
        let host = host();
        put(&host, b"first line\n");
        let id = host.file_id(Path::new(FILE)).expect("id");
        // A cursor that holds the file's identity and no first line: only the length tells the truncation.
        let mut cursor = Cursor {
            offset: 11,
            identity: Some(FileIdentity {
                dev: id.dev,
                ino: id.ino,
                first_line: None,
            }),
            ..cursor()
        };
        host.rewrite(Path::new(FILE), b"ab\n");
        assert_eq!(polled(&host, &mut cursor), ["ab"]);
        assert_eq!(cursor.offset, 3);
    }

    #[test]
    fn a_file_replaced_by_a_new_inode_is_read_from_0() {
        let host = host();
        put(&host, b"old\n");
        let mut cursor = cursor();
        assert_eq!(polled(&host, &mut cursor), ["old"]);
        // The same first line and a longer file: only the inode tells the replacement.
        put(&host, b"old\nnew\n");
        assert_eq!(polled(&host, &mut cursor), ["old", "new"]);
    }

    #[test]
    fn an_empty_file_after_a_truncation_sets_no_first_line_until_a_line_completes() {
        let host = host();
        put(&host, b"first\n");
        let mut cursor = cursor();
        polled(&host, &mut cursor);
        host.rewrite(Path::new(FILE), b"");
        assert!(polled(&host, &mut cursor).is_empty());
        assert_eq!(
            cursor
                .identity
                .as_ref()
                .map(|identity| identity.first_line.clone()),
            Some(None)
        );
        host.rewrite(Path::new(FILE), b"par");
        assert!(polled(&host, &mut cursor).is_empty());
        assert_eq!(
            cursor
                .identity
                .as_ref()
                .and_then(|identity| identity.first_line.clone()),
            None
        );
        host.rewrite(Path::new(FILE), b"part\n");
        assert_eq!(polled(&host, &mut cursor), ["part"]);
        assert_eq!(
            cursor.identity.and_then(|identity| identity.first_line),
            Some(b"part\n".to_vec())
        );
    }

    #[test]
    fn a_file_gone_before_its_read_reads_as_absent() {
        let host = host();
        put(&host, b"a\n");
        let mut cursor = cursor();
        polled(&host, &mut cursor);
        host.rewrite(Path::new(FILE), b"a\nb\n");
        host.state.lock().expect("state").errors.insert(
            ("read_from", PathBuf::from(FILE)),
            Box::new(|| std::io::ErrorKind::NotFound.into()),
        );
        assert!(polled(&host, &mut cursor).is_empty());
        assert_eq!((cursor.offset, cursor.identity), (0, None));
    }

    #[test]
    fn a_read_failure_is_the_error_and_leaves_the_cursor_as_it_was() {
        let host = host();
        put(&host, b"a\n");
        let mut cursor = cursor();
        polled(&host, &mut cursor);
        host.rewrite(Path::new(FILE), b"a\nb\n");
        host.state.lock().expect("state").errors.insert(
            ("read_from", PathBuf::from(FILE)),
            Box::new(|| std::io::ErrorKind::PermissionDenied.into()),
        );
        let before = cursor.clone();
        assert_eq!(
            poll(&host, &mut cursor, 16).expect_err("unreadable").kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(cursor, before);
    }

    #[test]
    fn a_cursor_with_no_identity_takes_the_files_and_keeps_its_offset() {
        let host = host();
        put(&host, b"a\nb\n");
        let mut cursor = Cursor {
            offset: 2,
            ..cursor()
        };
        assert_eq!(polled(&host, &mut cursor), ["b"]);
        let id = host.file_id(Path::new(FILE)).expect("id");
        assert_eq!(
            cursor.identity,
            Some(FileIdentity {
                dev: id.dev,
                ino: id.ino,
                first_line: None
            })
        );
    }
}
