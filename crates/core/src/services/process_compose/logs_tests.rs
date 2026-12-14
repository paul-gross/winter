//! Logs acceptance through the provider, with in-memory ports.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::ProcessCompose;
use super::logs::READ_BYTES;
use crate::diagnostics::Diagnostics;
use crate::files::MemoryFiles;
use crate::logging::Log;
use crate::process::{Interrupts, ProcessEnv};
use crate::services::host::{MemoryHost, ProviderHost};
use crate::services::provider::{
    Closed, Invocation, LogOptions, LogRecord, LogSink, ProviderFailure, ServiceProvider, Tail,
};
use crate::services::testing::{Lookup, invoking};

const CONFIG: &str = "/ws/.winter/config/service-process-compose/config.toml";
const ALPHA_LOGS: &str = "/ws/alpha/.winter/process-compose/logs";
const BETA_LOGS: &str = "/ws/beta/.winter/process-compose/logs";
const WORKSPACE_LOGS: &str = "/ws/.winter/process-compose/logs";

/// A sink that keeps what it is given and closes once it holds `limit` records.
#[derive(Default)]
struct Kept {
    records: Vec<LogRecord>,
    limit: Option<usize>,
}

impl LogSink for Kept {
    fn record(&mut self, record: LogRecord) -> Result<(), Closed> {
        if self.limit.is_some_and(|limit| self.records.len() >= limit) {
            return Err(Closed);
        }
        self.records.push(record);
        Ok(())
    }
}

impl Kept {
    /// Each record as `<env>/<svc>: <msg>`.
    fn shown(&self) -> Vec<String> {
        self.records
            .iter()
            .map(|record| format!("{}/{}: {}", record.env, record.svc, record.msg))
            .collect()
    }
}

/// A host with `process-compose` on `/bin`, and each log directory made.
fn host() -> MemoryHost {
    let host = MemoryHost::default();
    host.state
        .lock()
        .expect("state")
        .executable
        .insert("/bin/process-compose".into());
    for directory in [ALPHA_LOGS, BETA_LOGS, WORKSPACE_LOGS] {
        host.create_dir_all(Path::new(directory), 0o700)
            .expect("logs");
    }
    host
}

/// Project services `api` and `web`, and the workspace service `dash`.
fn declaration() -> MemoryFiles {
    let service = |name: &str, scope: &str| {
        format!("[[service]]\nname = \"{name}\"\ncmd = \"run\"\nscope = \"{scope}\"\n")
    };
    let text = [
        service("api", "project"),
        service("web", "project"),
        service("dash", "workspace"),
    ]
    .concat();
    MemoryFiles::default().with(CONFIG, text.as_bytes())
}

fn put(host: &MemoryHost, directory: &str, service: &str, lines: &[String]) {
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    host.replace(
        &Path::new(directory).join(format!("{service}.log")),
        text.as_bytes(),
    )
    .expect("log");
}

/// A JSON log line of `message` at second `second` of a fixed minute.
fn at(second: u8, message: &str) -> String {
    format!(r#"{{"message":"{message}","time":"2026-01-02T03:04:{second:02}Z"}}"#)
}

fn second(second: u8) -> OffsetDateTime {
    OffsetDateTime::parse("2026-01-02T03:04:00Z", &Rfc3339).expect("time")
        + time::Duration::seconds(i64::from(second))
}

fn options(tail: Tail) -> LogOptions {
    LogOptions {
        tail,
        since: None,
        until: None,
        follow: false,
        timestamps: false,
    }
}

/// Makes every read of `path` through `method` fail the test.
fn tripwire(host: &MemoryHost, method: &'static str, path: &Path) {
    let shown = path.display().to_string();
    host.state.lock().expect("state").errors.insert(
        (method, path.to_path_buf()),
        Box::new(move || panic!("{method} of {shown} is read")),
    );
}

/// Makes every read of `path` through `method` fail with permission denied.
fn refuse(host: &MemoryHost, method: &'static str, path: &Path) {
    host.state.lock().expect("state").errors.insert(
        (method, path.to_path_buf()),
        Box::new(|| std::io::ErrorKind::PermissionDenied.into()),
    );
}

/// Runs `logs` through `ServiceProvider` with `WINTER_ENV` set; answers it and what was written on stderr, and
/// checks that no program started and the host saw no mutation or lock.
fn logs(
    files: &MemoryFiles,
    host: &MemoryHost,
    patterns: &[&str],
    options: &LogOptions,
    sink: &mut Kept,
) -> (Result<(), ProviderFailure>, String) {
    host.state.lock().expect("state").mutations.clear();
    let programs = Lookup::default();
    let patterns: Vec<String> = patterns.iter().map(|&pattern| pattern.to_owned()).collect();
    let vars = [("PATH", "/bin"), ("WINTER_ENV", "alpha")];
    let provider: &dyn ServiceProvider = &ProcessCompose;
    let answer = invoking(files, host, &programs, &vars, |call| {
        provider.logs(call, &patterns, options, sink)
    });
    assert_eq!(programs.count(), 0, "a program started");
    let mutations = &host.state.lock().expect("state").mutations;
    assert!(mutations.is_empty(), "logs mutated the host: {mutations:?}");
    answer
}

#[test]
fn the_services_of_a_scope_are_merged_by_time_with_untimed_lines_first() {
    let host = host();
    put(&host, ALPHA_LOGS, "api", &[at(2, "a2"), at(4, "a4")]);
    put(
        &host,
        ALPHA_LOGS,
        "web",
        &[at(1, "w1"), "plain".into(), at(3, "w3")],
    );
    let mut sink = Kept::default();
    let (answer, written) = logs(
        &declaration(),
        &host,
        &["alpha"],
        &options(Tail::All),
        &mut sink,
    );
    answer.expect("logs");
    assert_eq!(written, "");
    assert_eq!(
        sink.shown(),
        [
            "alpha/web: plain",
            "alpha/web: w1",
            "alpha/api: a2",
            "alpha/web: w3",
            "alpha/api: a4",
        ]
    );
    assert_eq!(sink.records[1].ts, Some(second(1)));
    assert_eq!(sink.records[0].ts, None);
}

#[test]
fn equal_times_keep_the_order_of_the_file() {
    let host = host();
    put(&host, ALPHA_LOGS, "api", &[at(1, "first"), at(1, "second")]);
    let mut sink = Kept::default();
    let (answer, _) = logs(
        &declaration(),
        &host,
        &["alpha/api"],
        &options(Tail::All),
        &mut sink,
    );
    answer.expect("logs");
    assert_eq!(sink.shown(), ["alpha/api: first", "alpha/api: second"]);
}

#[test]
fn ties_across_services_keep_the_sorted_service_order() {
    let host = host();
    put(&host, ALPHA_LOGS, "web", &["w-plain".into(), at(1, "w1")]);
    put(&host, ALPHA_LOGS, "api", &[at(1, "a1"), "a-plain".into()]);
    let mut sink = Kept::default();
    let (answer, _) = logs(
        &declaration(),
        &host,
        &["alpha"],
        &options(Tail::All),
        &mut sink,
    );
    answer.expect("logs");
    assert_eq!(
        sink.shown(),
        [
            "alpha/api: a-plain",
            "alpha/web: w-plain",
            "alpha/api: a1",
            "alpha/web: w1",
        ]
    );
}

#[test]
fn a_file_longer_than_one_read_is_read_to_its_end() {
    let host = host();
    let lines: Vec<String> = (0..1000)
        .map(|index| format!("line {index:04} {}", "x".repeat(90)))
        .collect();
    let total: usize = lines.iter().map(|line| line.len() + 1).sum();
    assert!(total > 65_536, "{total}");
    put(&host, ALPHA_LOGS, "api", &lines);
    let mut sink = Kept::default();
    let (answer, _) = logs(
        &declaration(),
        &host,
        &["alpha/api"],
        &options(Tail::All),
        &mut sink,
    );
    answer.expect("logs");
    let read: Vec<&str> = sink
        .records
        .iter()
        .map(|record| record.msg.as_str())
        .collect();
    assert_eq!(read, lines);
}

#[test]
fn the_bounds_apply_before_the_tail() {
    let host = host();
    put(&host, ALPHA_LOGS, "api", &[at(1, "inside"), at(5, "after")]);
    let bounded = LogOptions {
        until: Some(second(3)),
        ..options(Tail::Last(1))
    };
    let mut sink = Kept::default();
    let (answer, _) = logs(&declaration(), &host, &["alpha/api"], &bounded, &mut sink);
    answer.expect("logs");
    assert_eq!(sink.shown(), ["alpha/api: inside"]);
}

#[test]
fn last_1_keeps_the_last_line_of_each_service() {
    let host = host();
    put(&host, ALPHA_LOGS, "api", &[at(1, "a1"), at(5, "a5")]);
    put(&host, ALPHA_LOGS, "web", &[at(2, "w2"), at(3, "w3")]);
    let mut sink = Kept::default();
    let (answer, _) = logs(
        &declaration(),
        &host,
        &["alpha"],
        &options(Tail::Last(1)),
        &mut sink,
    );
    answer.expect("logs");
    assert_eq!(sink.shown(), ["alpha/web: w3", "alpha/api: a5"]);
}

#[test]
fn since_and_until_equal_to_a_lines_time_keep_it() {
    let host = host();
    put(
        &host,
        ALPHA_LOGS,
        "api",
        &[
            at(1, "before"),
            at(2, "since"),
            "untimed".into(),
            at(3, "until"),
            at(4, "after"),
        ],
    );
    let bounded = LogOptions {
        since: Some(second(2)),
        until: Some(second(3)),
        ..options(Tail::All)
    };
    let mut sink = Kept::default();
    let (answer, _) = logs(&declaration(), &host, &["alpha/api"], &bounded, &mut sink);
    answer.expect("logs");
    assert_eq!(
        sink.shown(),
        ["alpha/api: untimed", "alpha/api: since", "alpha/api: until"]
    );
}

#[test]
fn a_wildcard_scope_is_refused_before_any_read_whatever_winter_env_holds() {
    let host = host();
    put(&host, ALPHA_LOGS, "api", &[at(1, "a1")]);
    tripwire(&host, "list_dir", Path::new(ALPHA_LOGS));
    let api = Path::new(ALPHA_LOGS).join("api.log");
    tripwire(&host, "file_id", &api);
    tripwire(&host, "read_from", &api);
    let mut sink = Kept::default();
    let (answer, written) = logs(
        &declaration(),
        &host,
        &["*/api"],
        &options(Tail::All),
        &mut sink,
    );
    assert_eq!(
        answer.expect_err("refused"),
        ProviderFailure {
            kind: crate::services::provider::ProviderFailureKind::Other,
            exit: 1,
            message: "logs: scope '*' must be one concrete scope, not empty or a pattern".into(),
        }
    );
    assert_eq!(written, "");
    assert!(sink.records.is_empty());
}

#[test]
fn the_log_file_of_an_undeclared_service_is_read_and_other_entries_are_not() {
    let host = host();
    put(&host, ALPHA_LOGS, "extra", &[at(1, "x1")]);
    put(&host, ALPHA_LOGS, "api", &[at(2, "a2")]);
    host.replace(&Path::new(ALPHA_LOGS).join("notes.txt"), b"skip\n")
        .expect("other");
    let directory = Path::new(ALPHA_LOGS).join("dir.log");
    host.create_dir_all(&directory, 0o700).expect("a directory");
    let bare = Path::new(ALPHA_LOGS).join(".log");
    host.replace(&bare, b"no stem\n").expect("bare");
    for path in [&directory, &bare] {
        tripwire(&host, "file_id", path);
        tripwire(&host, "read_from", path);
    }
    let mut sink = Kept::default();
    let (answer, written) = logs(
        &declaration(),
        &host,
        &["alpha"],
        &options(Tail::All),
        &mut sink,
    );
    answer.expect("logs");
    assert_eq!(written, "");
    assert_eq!(sink.shown(), ["alpha/extra: x1", "alpha/api: a2"]);
}

#[test]
fn a_service_glob_selects_within_its_scope() {
    let host = host();
    put(&host, ALPHA_LOGS, "api", &[at(1, "a1")]);
    put(&host, ALPHA_LOGS, "web", &[at(2, "w2")]);
    put(&host, BETA_LOGS, "api", &[at(3, "b3")]);
    let mut sink = Kept::default();
    let (answer, _) = logs(
        &declaration(),
        &host,
        &["beta/a*", "alpha/w*"],
        &options(Tail::All),
        &mut sink,
    );
    answer.expect("logs");
    assert_eq!(sink.shown(), ["beta/api: b3", "alpha/web: w2"]);
}

#[test]
fn the_workspace_scope_reads_the_workspace_log_directory() {
    let host = host();
    put(&host, WORKSPACE_LOGS, "dash", &[at(1, "d1")]);
    put(&host, ALPHA_LOGS, "dash", &[at(2, "elsewhere")]);
    let mut sink = Kept::default();
    let (answer, _) = logs(
        &declaration(),
        &host,
        &["workspace"],
        &options(Tail::All),
        &mut sink,
    );
    answer.expect("logs");
    assert_eq!(sink.shown(), ["workspace/dash: d1"]);
}

#[test]
fn an_unreadable_log_directory_warns_once_and_other_scopes_are_still_read() {
    let host = host();
    put(&host, ALPHA_LOGS, "extra", &[at(1, "hidden")]);
    put(&host, BETA_LOGS, "api", &[at(2, "b2")]);
    refuse(&host, "list_dir", Path::new(ALPHA_LOGS));
    let mut sink = Kept::default();
    let (answer, written) = logs(
        &declaration(),
        &host,
        &["alpha", "beta"],
        &options(Tail::All),
        &mut sink,
    );
    answer.expect("logs");
    assert_eq!(written.lines().count(), 1, "{written}");
    assert!(
        written.starts_with(&format!("warning: cannot read {ALPHA_LOGS}: ")),
        "{written}"
    );
    assert!(written.contains("permission denied"), "{written}");
    assert_eq!(sink.shown(), ["beta/api: b2"]);
}

#[test]
fn an_unreadable_log_file_warns_once_and_the_other_files_are_still_read() {
    let host = host();
    put(&host, ALPHA_LOGS, "api", &[at(1, "a1")]);
    put(&host, ALPHA_LOGS, "web", &[at(2, "w2")]);
    let api = Path::new(ALPHA_LOGS).join("api.log");
    refuse(&host, "read_from", &api);
    let mut sink = Kept::default();
    let (answer, written) = logs(
        &declaration(),
        &host,
        &["alpha"],
        &options(Tail::All),
        &mut sink,
    );
    answer.expect("logs");
    assert_eq!(written.lines().count(), 1, "{written}");
    assert!(written.contains(&api.display().to_string()), "{written}");
    assert_eq!(sink.shown(), ["alpha/web: w2"]);
}

#[test]
fn a_closing_sink_ends_the_action_with_ok_and_nothing_more_is_read() {
    let host = host();
    put(&host, ALPHA_LOGS, "api", &[at(1, "a1"), at(2, "a2")]);
    put(&host, BETA_LOGS, "api", &[at(3, "b3")]);
    tripwire(&host, "list_dir", Path::new(BETA_LOGS));
    tripwire(&host, "read_from", &Path::new(BETA_LOGS).join("api.log"));
    let mut sink = Kept {
        limit: Some(1),
        ..Kept::default()
    };
    let (answer, written) = logs(
        &declaration(),
        &host,
        &["alpha", "beta"],
        &options(Tail::All),
        &mut sink,
    );
    answer.expect("a closed sink is no failure");
    assert_eq!(written, "");
    assert_eq!(sink.shown(), ["alpha/api: a1"]);
}

#[test]
fn a_missing_log_directory_or_file_yields_nothing() {
    let host = MemoryHost::default();
    host.state
        .lock()
        .expect("state")
        .executable
        .insert("/bin/process-compose".into());
    let mut sink = Kept::default();
    let (answer, written) = logs(
        &declaration(),
        &host,
        &["alpha"],
        &options(Tail::All),
        &mut sink,
    );
    answer.expect("logs");
    assert_eq!(written, "");
    assert!(sink.records.is_empty());
}

#[test]
fn a_declaration_failure_reads_as_the_declared_failure() {
    let broken = MemoryFiles::default().with(
        CONFIG,
        b"[[service]]\nname = \"a\"\ncmd = \"run\"\nport = 0\n",
    );
    let mut sink = Kept::default();
    let (answer, _) = logs(&broken, &host(), &["alpha"], &options(Tail::All), &mut sink);
    let failure = answer.expect_err("declarations");
    assert_eq!(failure.exit, 1);
    assert!(failure.message.starts_with(CONFIG), "{}", failure.message);
}

#[test]
fn a_missing_program_fails_before_any_read() {
    let host = host();
    host.state.lock().expect("state").executable.clear();
    tripwire(&host, "list_dir", Path::new(ALPHA_LOGS));
    let mut sink = Kept::default();
    let (answer, _) = logs(
        &declaration(),
        &host,
        &["alpha"],
        &options(Tail::All),
        &mut sink,
    );
    assert!(answer.expect_err("absent").message.contains("not on PATH"));
}

/// Appends `lines` to an existing log file in place, as its writer would: the same inode, and no mutation.
fn grow(host: &MemoryHost, directory: &str, service: &str, lines: &[String]) {
    let path = Path::new(directory).join(format!("{service}.log"));
    let mut bytes = host.read(&path).expect("log");
    for line in lines {
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
    }
    host.rewrite(&path, &bytes);
}

fn follows(tail: Tail) -> LogOptions {
    LogOptions {
        follow: true,
        ..options(tail)
    }
}

/// What a follow left: its answer, what it wrote on stderr, and the length of each sleep it took.
struct Followed {
    answer: Result<(), ProviderFailure>,
    written: String,
    sleeps: Vec<Duration>,
}

/// Follows `patterns` through `ServiceProvider` until the interrupt noted at sleep `stop`; `each(host, n)` runs
/// at every sleep `n` before it, after the clock has advanced. Checks that no program started and that the call
/// changed nothing on the host: every mutation is a `replace` that `each` made.
fn follow(
    host: &Arc<MemoryHost>,
    patterns: &[&str],
    options: &LogOptions,
    sink: &mut Kept,
    stop: usize,
    each: impl Fn(&MemoryHost, usize) + Send + Sync + 'static,
) -> Followed {
    host.state.lock().expect("state").mutations.clear();
    let interrupts = Arc::new(Interrupts::new());
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let (noting, weak, slept) = (
        interrupts.clone(),
        Arc::downgrade(host),
        AtomicUsize::new(0),
    );
    let (recorded, last) = (sleeps.clone(), Mutex::new(host.monotonic()));
    host.set_on_sleep(move || {
        let host = weak.upgrade().expect("the host");
        let now = host.monotonic();
        let mut last = last.lock().expect("last");
        recorded.lock().expect("sleeps").push(now - *last);
        *last = now;
        let at = slept.fetch_add(1, Ordering::SeqCst) + 1;
        if at >= stop {
            noting.note();
        } else {
            each(&host, at);
        }
    });
    let programs = Lookup::default();
    let patterns: Vec<String> = patterns.iter().map(|&pattern| pattern.to_owned()).collect();
    let snapshot = ProcessEnv::from_vars([("PATH".into(), "/bin".into())]);
    let files = declaration();
    let mut err = Vec::new();
    let answer = {
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let mut call = Invocation {
            root: Path::new("/ws"),
            service_prefix: "acme",
            ports_per_env: 10,
            snapshot: &snapshot,
            files: &files,
            host: &**host,
            programs: &programs,
            interrupts: &interrupts,
            diagnostics: &mut diagnostics,
        };
        let provider: &dyn ServiceProvider = &ProcessCompose;
        provider.logs(&mut call, &patterns, options, sink)
    };
    host.state.lock().expect("state").on_sleep = None;
    assert_eq!(programs.count(), 0, "a program started");
    let mutations = &host.state.lock().expect("state").mutations;
    assert!(
        mutations.iter().all(|(method, _)| *method == "replace"),
        "logs mutated the host: {mutations:?}"
    );
    let sleeps = sleeps.lock().expect("sleeps").clone();
    Followed {
        answer,
        written: String::from_utf8(err).expect("utf-8 diagnostics"),
        sleeps,
    }
}

fn shared() -> Arc<MemoryHost> {
    Arc::new(host())
}

/// `count` JSON lines of `prefix`, each about a hundred bytes.
fn many(prefix: &str, count: usize) -> Vec<String> {
    (0..count)
        .map(|index| format!("{prefix}{index:06} {}", "x".repeat(90)))
        .collect()
}

#[test]
fn a_busy_scope_holds_back_another_scopes_line_for_no_more_than_one_round() {
    let host = shared();
    put(&host, ALPHA_LOGS, "api", &[]);
    put(&host, BETA_LOGS, "api", &[]);
    let busy = many("a", 10_000);
    let added = busy.clone();
    let mut sink = Kept::default();
    let followed = follow(
        &host,
        &["alpha/api", "beta/api"],
        &follows(Tail::All),
        &mut sink,
        4,
        move |host, at| {
            if at == 1 {
                grow(host, ALPHA_LOGS, "api", &added);
                grow(host, BETA_LOGS, "api", &["b1".into()]);
            }
        },
    );
    followed.answer.expect("follow");
    assert_eq!(followed.written, "");
    let shown = sink.shown();
    let beta = shown
        .iter()
        .position(|line| line == "beta/api: b1")
        .expect("beta's line");
    let before: usize = sink.records[..beta]
        .iter()
        .map(|record| record.msg.len() + 1)
        .sum();
    assert!(before <= READ_BYTES, "{before} bytes of alpha came first");
    assert!(before > 0, "alpha's first round came first");
    let alpha: Vec<&str> = sink
        .records
        .iter()
        .filter(|record| record.env == "alpha")
        .map(|record| record.msg.as_str())
        .collect();
    assert_eq!(alpha, busy);
}

#[test]
fn a_file_that_gains_a_megabyte_is_read_at_most_65_536_bytes_a_round() {
    let host = shared();
    put(&host, ALPHA_LOGS, "api", &[]);
    put(&host, BETA_LOGS, "api", &["b0".into()]);
    let mut sink = Kept::default();
    let followed = follow(
        &host,
        &["alpha/api", "beta/api"],
        &follows(Tail::All),
        &mut sink,
        4,
        move |host, at| {
            if at == 1 {
                grow(host, ALPHA_LOGS, "api", &many("a", 10_000));
            }
        },
    );
    followed.answer.expect("follow");
    let alpha = Path::new(ALPHA_LOGS).join("api.log");
    let beta = Path::new(BETA_LOGS).join("api.log");
    // Each round reads beta's cursor with one read of READ_BYTES: the reads between two of them are one round's.
    let reads = host.state.lock().expect("state").reads.clone();
    let rounds: Vec<Vec<&(PathBuf, u64, usize)>> = reads
        .split(|(path, _, max)| *path == beta && *max == READ_BYTES)
        .map(|round| round.iter().filter(|(path, ..)| *path == alpha).collect())
        .collect();
    let busy = rounds
        .iter()
        .filter(|round| round.iter().any(|(_, offset, _)| *offset > 0))
        .count();
    assert!(busy >= 15, "{busy} rounds read the megabyte");
    for round in &rounds {
        let full: Vec<_> = round
            .iter()
            .filter(|(_, _, max)| *max >= READ_BYTES)
            .collect();
        assert!(full.len() <= 1, "{round:?}");
        assert!(
            full.iter().all(|(_, _, max)| *max == READ_BYTES),
            "{round:?}"
        );
    }
    assert_eq!(
        sink.records
            .iter()
            .filter(|record| record.env == "alpha")
            .count(),
        10_000
    );
}

#[test]
fn a_file_truncated_by_a_restart_between_rounds_is_read_from_its_new_first_line_once() {
    let host = shared();
    put(&host, ALPHA_LOGS, "api", &["a1".into(), "a2".into()]);
    let api = Path::new(ALPHA_LOGS).join("api.log");
    let ino = host.file_id(&api).expect("api").ino;
    let mut sink = Kept::default();
    let followed = follow(
        &host,
        &["alpha/api"],
        &follows(Tail::All),
        &mut sink,
        7,
        move |host, at| match at {
            // Past the old offset: only the first line tells the truncation.
            1 => host.rewrite(&Path::new(ALPHA_LOGS).join("api.log"), b"r1\nr2\nr3\n"),
            4 => grow(host, ALPHA_LOGS, "api", &["r4".into()]),
            _ => {}
        },
    );
    followed.answer.expect("follow");
    assert_eq!(host.file_id(&api).expect("api").ino, ino);
    assert_eq!(
        sink.shown(),
        [
            "alpha/api: a1",
            "alpha/api: a2",
            "alpha/api: r1",
            "alpha/api: r2",
            "alpha/api: r3",
            "alpha/api: r4",
        ]
    );
}

#[test]
fn an_idle_round_sleeps_250_ms_in_slices_of_at_most_100_ms() {
    let host = shared();
    put(&host, ALPHA_LOGS, "api", &[]);
    let mut sink = Kept::default();
    let followed = follow(
        &host,
        &["alpha/api"],
        &follows(Tail::All),
        &mut sink,
        7,
        |_, _| {},
    );
    followed.answer.expect("follow");
    let ms = Duration::from_millis;
    assert_eq!(
        followed.sleeps,
        [ms(100), ms(100), ms(50), ms(100), ms(100), ms(50), ms(100)]
    );
}

#[test]
fn an_interrupt_noted_during_a_sleep_ends_the_action_within_100_ms_with_ok() {
    let host = shared();
    put(&host, ALPHA_LOGS, "api", &["a1".into()]);
    let start = host.monotonic();
    let mut sink = Kept::default();
    let followed = follow(
        &host,
        &["alpha/api"],
        &follows(Tail::All),
        &mut sink,
        1,
        |_, _| {},
    );
    followed.answer.expect("an interrupt is no failure");
    assert_eq!(followed.written, "");
    assert_eq!(followed.sleeps, [Duration::from_millis(100)]);
    assert_eq!(host.monotonic() - start, Duration::from_millis(100));
    assert_eq!(sink.shown(), ["alpha/api: a1"]);
}

#[test]
fn a_sink_answering_closed_ends_the_follow_with_ok() {
    let host = shared();
    put(&host, ALPHA_LOGS, "api", &["a1".into()]);
    let mut sink = Kept {
        limit: Some(2),
        ..Kept::default()
    };
    let followed = follow(
        &host,
        &["alpha/api"],
        &follows(Tail::All),
        &mut sink,
        100,
        |host, at| {
            if at == 1 {
                grow(host, ALPHA_LOGS, "api", &["a2".into(), "a3".into()]);
            }
        },
    );
    followed.answer.expect("a closed sink is no failure");
    assert_eq!(sink.shown(), ["alpha/api: a1", "alpha/api: a2"]);
    assert_eq!(
        followed.sleeps.len(),
        3,
        "the follow went on after the close"
    );
}

#[test]
fn a_log_file_appearing_during_follow_is_read_from_its_first_line() {
    let host = shared();
    let mut sink = Kept::default();
    let followed = follow(
        &host,
        &["alpha"],
        &follows(Tail::All),
        &mut sink,
        4,
        |host, at| {
            if at == 1 {
                put(host, ALPHA_LOGS, "extra", &["x1".into(), "x2".into()]);
                put(host, ALPHA_LOGS, "api", &["a1".into()]);
            }
        },
    );
    followed.answer.expect("follow");
    assert_eq!(
        sink.shown(),
        ["alpha/api: a1", "alpha/extra: x1", "alpha/extra: x2"]
    );
}

#[test]
fn each_round_reads_scopes_in_the_order_first_given_and_services_sorted() {
    let host = shared();
    for (directory, service) in [(ALPHA_LOGS, "web"), (ALPHA_LOGS, "api"), (BETA_LOGS, "api")] {
        put(&host, directory, service, &[]);
    }
    let mut sink = Kept::default();
    let followed = follow(
        &host,
        &["beta", "alpha"],
        &follows(Tail::All),
        &mut sink,
        4,
        |host, at| {
            if at == 1 {
                grow(host, ALPHA_LOGS, "web", &["w1".into()]);
                grow(host, ALPHA_LOGS, "api", &["a1".into()]);
                grow(host, BETA_LOGS, "api", &["b1".into()]);
            }
        },
    );
    followed.answer.expect("follow");
    assert_eq!(
        sink.shown(),
        ["beta/api: b1", "alpha/api: a1", "alpha/web: w1"]
    );
}

#[test]
fn follow_keeps_the_backlog_tail_and_applies_the_bounds_but_no_tail_to_new_lines() {
    let host = shared();
    put(&host, ALPHA_LOGS, "api", &[at(1, "a1"), at(2, "a2")]);
    let bounded = LogOptions {
        until: Some(second(5)),
        ..follows(Tail::Last(1))
    };
    let mut sink = Kept::default();
    let followed = follow(&host, &["alpha/api"], &bounded, &mut sink, 4, |host, n| {
        if n == 1 {
            grow(
                host,
                ALPHA_LOGS,
                "api",
                &[at(3, "a3"), at(4, "a4"), at(9, "late")],
            );
        }
    });
    followed.answer.expect("follow");
    assert_eq!(
        sink.shown(),
        ["alpha/api: a2", "alpha/api: a3", "alpha/api: a4"]
    );
}

#[test]
fn an_unreadable_followed_file_warns_once_and_the_others_are_still_followed() {
    let host = shared();
    put(&host, ALPHA_LOGS, "api", &["a1".into()]);
    put(&host, ALPHA_LOGS, "web", &[]);
    let api = Path::new(ALPHA_LOGS).join("api.log");
    let mut sink = Kept::default();
    let followed = follow(
        &host,
        &["alpha"],
        &follows(Tail::All),
        &mut sink,
        7,
        |host, at| {
            if at == 1 {
                refuse(host, "read_from", &Path::new(ALPHA_LOGS).join("api.log"));
                grow(host, ALPHA_LOGS, "web", &["w1".into()]);
            }
        },
    );
    followed.answer.expect("follow");
    assert_eq!(followed.written.lines().count(), 1, "{}", followed.written);
    assert!(
        followed.written.contains(&api.display().to_string()),
        "{}",
        followed.written
    );
    assert_eq!(sink.shown(), ["alpha/api: a1", "alpha/web: w1"]);
}
