//! Logs acceptance through the provider, with in-memory ports.

use std::path::Path;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::ProcessCompose;
use crate::files::MemoryFiles;
use crate::services::host::{MemoryHost, ProviderHost};
use crate::services::provider::{
    Closed, LogOptions, LogRecord, LogSink, ProviderFailure, ServiceProvider, Tail,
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
            exit: 1,
            message: "logs: scope '*' must be one concrete scope, not empty or a pattern".into(),
        }
    );
    assert_eq!(written, "");
    assert!(sink.records.is_empty());
}

#[test]
fn follow_fails_naming_the_action_before_any_read() {
    let host = host();
    put(&host, ALPHA_LOGS, "api", &[at(1, "a1")]);
    tripwire(&host, "list_dir", Path::new(ALPHA_LOGS));
    let api = Path::new(ALPHA_LOGS).join("api.log");
    tripwire(&host, "file_id", &api);
    tripwire(&host, "read_from", &api);
    let following = LogOptions {
        follow: true,
        ..options(Tail::All)
    };
    let mut sink = Kept::default();
    let (answer, written) = logs(&declaration(), &host, &["alpha"], &following, &mut sink);
    let failure = answer.expect_err("unbuilt");
    assert_eq!(failure.exit, 1);
    assert!(failure.message.contains("`logs`"), "{}", failure.message);
    assert_eq!(written, "");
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
