//! The domain entry of `service logs`: the patterns are routed, each routed provider's backlog is drained in
//! provider order through one filter, render, and tail, and the kept lines are written once, after the last
//! provider returns. No variables of a scope are computed.

use std::collections::VecDeque;
use std::io::Write;
use std::time::Duration;

use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, PrimitiveDateTime, UtcOffset};

use super::commands::{ServiceEnd, ended, failure_line, no_provider, reported};
use super::dispatch::{DispatchError, DispatchPorts, PatternParts};
use super::provider::{Backend, Closed, LogOptions, LogRecord, LogSink, ProviderFailure, Tail};
use super::route::{Routed, Routing, route};
use super::{ProviderIndex, ReadDeclared, active, declared_index};
use crate::diagnostics::{self, Diagnostics};
use crate::output;
use crate::pattern_match::{fnmatchcase, is_glob};
use crate::termination::repr;

const PARTLY_BOUNDED: &str =
    "warning: the time bounds were partly applied: a record with no timestamp is kept";
const UNTIMED: &str = "warning: a record with no timestamp is printed without one";

/// One bound of a time range, as given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogBound {
    /// This long before the invocation reads the clock.
    Ago(Duration),
    At(OffsetDateTime),
}

impl LogBound {
    /// The instant the bound stands for when the time is `now`; a bound before the representable range is the
    /// start of that range.
    fn resolve(self, now: OffsetDateTime) -> OffsetDateTime {
        match self {
            Self::At(instant) => instant,
            Self::Ago(duration) => time::Duration::try_from(duration)
                .ok()
                .and_then(|duration| now.checked_sub(duration))
                .unwrap_or_else(|| PrimitiveDateTime::MIN.assume_utc()),
        }
    }
}

/// What a backlog is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogRequest {
    pub tail: Tail,
    pub since: Option<LogBound>,
    pub until: Option<LogBound>,
    pub timestamps: bool,
}

/// How a `service logs` ended. Whatever there is to say about it is already written.
#[derive(Debug)]
pub enum LogsEnd {
    /// No provider is active.
    NoProvider,
    /// A provider's `declared` failed and no provider is routed a pattern; no call was made.
    Unrouted {
        /// The patterns that name nothing served, each once, in the order given.
        unmatched: Vec<String>,
    },
    Ran {
        /// The failed calls, in provider order.
        failures: Vec<(Backend, ProviderFailure)>,
        /// The patterns that name nothing served, each once, in the order given.
        unmatched: Vec<String>,
        /// Whether an interrupt was noted; nothing was written after it.
        interrupted: bool,
        /// Whether the lines could not be written to the end.
        closed: bool,
    },
}

/// Writes to `out` the backlog of the services `patterns` match: the last `request.tail` rendered lines over
/// every routed provider, or all of them, once the last provider has returned.
///
/// A sole provider is given every pattern. Of two or more, each is given the patterns that match a service it
/// owns, and those that match nothing are named in one warning while the others are served. A time bound is
/// resolved against the clock once, before any provider is called. A record is dropped when it matches no
/// pattern or lies outside the bounds. A provider that fails is one diagnostic, and its peers are still called.
///
/// The interrupt is deferred while the calls run, so that the running call returns; once one is noted no later
/// provider is called and nothing more is written.
///
/// Fails on a removed configuration layout, a name two providers declare, or a failed read of what the patterns
/// are matched against, with the diagnostic written and no call made.
pub fn logs(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    patterns: &[String],
    request: &LogRequest,
    out: &mut dyn Write,
) -> Result<LogsEnd, DispatchError> {
    let providers = match active(ports) {
        Ok(providers) => providers,
        Err(error) => return Err(reported(diagnostics, error)),
    };
    if providers.is_empty() {
        no_provider(diagnostics, &ports.workspace.root);
        return Ok(LogsEnd::NoProvider);
    }
    let index = declared_index(ports, diagnostics, &providers, ReadDeclared::WhenSeveral);
    if let Some(collision) = index.collision() {
        return Err(reported(diagnostics, collision));
    }
    let routing = match route(ports, &index, patterns) {
        Ok(routing) => routing,
        Err(error) => return Err(reported(diagnostics, error)),
    };

    let unmatched = unserved(&index, &routing, patterns);
    if !unmatched.is_empty() {
        diagnostics::notice(diagnostics.err, &unmatched_warning(&unmatched));
    }
    let declared_failed = index
        .entries
        .iter()
        .any(|entry| matches!(entry.declared, Some(Err(_))));
    if routing.routed.is_empty() && declared_failed {
        return Ok(LogsEnd::Unrouted { unmatched });
    }

    let now = ports.host.now();
    let options = LogOptions {
        tail: request.tail,
        since: request.since.map(|bound| bound.resolve(now)),
        until: request.until.map(|bound| bound.resolve(now)),
        follow: false,
        timestamps: request.timestamps,
    };
    let mut backlog = Backlog::new(patterns, &options);

    ports.interrupts.defer();
    let failures = call(ports, diagnostics, routing.routed, &options, &mut backlog);
    ports.interrupts.release();
    if ports.interrupts.pending() {
        return Ok(LogsEnd::Ran {
            failures,
            unmatched,
            interrupted: true,
            closed: false,
        });
    }

    // Read off the lines the tail kept, so that neither warning speaks of a record that is not printed.
    if backlog.lines.iter().any(|line| line.untimed) {
        if options.since.is_some() || options.until.is_some() {
            diagnostics::notice(diagnostics.err, PARTLY_BOUNDED);
        }
        if options.timestamps {
            diagnostics::notice(diagnostics.err, UNTIMED);
        }
    }
    let written = output::text(out, &backlog.text());
    let closed = ended(diagnostics, written) != ServiceEnd::Success;
    Ok(LogsEnd::Ran {
        failures,
        unmatched,
        interrupted: false,
        closed,
    })
}

/// The patterns that name nothing served, each once, in the order given: none with a sole provider, which owns
/// every service.
fn unserved(index: &ProviderIndex<'_>, routing: &Routing<'_>, patterns: &[String]) -> Vec<String> {
    if index.entries.len() == 1 {
        return Vec::new();
    }
    let mut unserved: Vec<String> = Vec::new();
    for pattern in patterns {
        if (routing.scope_failed.contains(pattern) || routing.unmatched.contains(pattern))
            && !unserved.contains(pattern)
        {
            unserved.push(pattern.clone());
        }
    }
    unserved
}

/// The one warning naming every pattern that names nothing served.
fn unmatched_warning(unmatched: &[String]) -> String {
    let named: Vec<String> = unmatched.iter().map(|pattern| repr(pattern)).collect();
    format!(
        "warning: no environment or declared service matches {}",
        named.join(", ")
    )
}

/// Drains each of `routed` into `backlog` in turn, until an interrupt is noted, writing the diagnostic of each
/// call that failed. The call an interrupt arrived in has no diagnostic.
fn call(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
    routed: Vec<Routed<'_>>,
    options: &LogOptions,
    backlog: &mut Backlog<'_>,
) -> Vec<(Backend, ProviderFailure)> {
    let mut failures = Vec::new();
    for Routed { provider, patterns } in routed {
        if ports.interrupts.pending() {
            break;
        }
        let backend = provider.backend();
        let result = provider.logs(
            &mut ports.invocation(diagnostics),
            &patterns,
            options,
            backlog,
        );
        if let Err(failure) = result {
            if !ports.interrupts.pending() {
                let line = failure_line(backend, &patterns.join(", "), &failure);
                diagnostics::notice(diagnostics.err, &line);
            }
            failures.push((backend, failure));
        }
    }
    failures
}

/// The sink of one backlog: it drops what was not asked for, renders what was, and keeps the last lines of the
/// tail, whichever provider each came from.
struct Backlog<'a> {
    patterns: &'a [String],
    options: &'a LogOptions,
    /// Whether each line opens with the service it is from.
    prefixed: bool,
    lines: VecDeque<Line>,
}

/// One rendered record of a backlog.
struct Line {
    text: String,
    /// Whether its record had no timestamp, to print or to hold against a time bound.
    untimed: bool,
}

impl<'a> Backlog<'a> {
    fn new(patterns: &'a [String], options: &'a LogOptions) -> Self {
        // One literal `<scope>/<service>` names the one service every line is from.
        let single = matches!(patterns, [pattern] if pattern.contains('/') && !is_glob(pattern));
        Self {
            patterns,
            options,
            prefixed: !single,
            lines: VecDeque::new(),
        }
    }

    /// Whether some pattern matches the service of `record`, segment by segment.
    fn asked_for(&self, record: &LogRecord) -> bool {
        self.patterns.iter().any(|pattern| {
            let parts = PatternParts::of(pattern);
            parts.matches(&record.env) && fnmatchcase(&record.svc, parts.service.unwrap_or("*"))
        })
    }

    /// Whether `ts` lies within the bounds, both inclusive.
    fn within(&self, ts: OffsetDateTime) -> bool {
        self.options.since.is_none_or(|since| ts >= since)
            && self.options.until.is_none_or(|until| ts <= until)
    }

    fn render(&self, record: &LogRecord) -> String {
        let mut line = String::new();
        if let (true, Some(ts)) = (self.options.timestamps, record.ts) {
            line.push_str(&stamp(ts));
            line.push(' ');
        }
        if self.prefixed {
            line.push_str(&record.env);
            line.push('/');
            line.push_str(&record.svc);
            line.push_str(" | ");
        }
        line.push_str(&record.msg);
        line
    }

    /// The kept lines, each ended by a newline.
    fn text(&self) -> String {
        self.lines
            .iter()
            .flat_map(|line| [line.text.as_str(), "\n"])
            .collect()
    }
}

impl LogSink for Backlog<'_> {
    fn record(&mut self, record: LogRecord) -> Result<(), Closed> {
        if !self.asked_for(&record) || record.ts.is_some_and(|ts| !self.within(ts)) {
            return Ok(());
        }
        let line = Line {
            text: self.render(&record),
            untimed: record.ts.is_none(),
        };
        self.lines.push_back(line);
        if let Tail::Last(kept) = self.options.tail {
            while self.lines.len() > kept as usize {
                self.lines.pop_front();
            }
        }
        Ok(())
    }
}

/// `ts` in UTC to the second, as `2026-01-01T00:00:00Z`.
fn stamp(ts: OffsetDateTime) -> String {
    // A time the conversion or the format cannot hold keeps what it was given as.
    let utc = ts.checked_to_offset(UtcOffset::UTC).unwrap_or(ts);
    utc.replace_nanosecond(0)
        .ok()
        .and_then(|whole| whole.format(&Rfc3339).ok())
        .unwrap_or_else(|| utc.to_string())
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use super::super::testing::{
        Fixture, LOOKUP, Lookup, Recorded, RecordingProvider, STATE, Script, env_service, failure,
        owned, workspace_service,
    };
    use super::*;
    use crate::logging::Log;

    /// A fixture of some active providers, with the script of each.
    struct Active {
        fixture: Fixture,
        scripts: Vec<(Backend, Arc<Mutex<Script>>)>,
    }

    /// What one `logs` answered and wrote.
    struct Run {
        answer: Result<LogsEnd, DispatchError>,
        out: String,
        err: String,
    }

    impl Active {
        fn new(providers: Vec<(Backend, Script)>) -> Self {
            Self::over(STATE, providers)
        }

        fn over(state: &str, providers: Vec<(Backend, Script)>) -> Self {
            let mut fixture = Fixture::new(LOOKUP, state, Script::default());
            let mut scripts = Vec::new();
            for (backend, script) in providers {
                let provider = RecordingProvider::new(backend, script);
                scripts.push((backend, Arc::clone(&provider.script)));
                fixture = fixture.activating(provider);
            }
            Self { fixture, scripts }
        }

        fn run(&self, patterns: &[&str], request: LogRequest) -> Run {
            let mut out = Vec::new();
            let (answer, err) = self.run_to(patterns, request, &mut out);
            Run {
                answer,
                out: String::from_utf8(out).expect("UTF-8"),
                err,
            }
        }

        fn run_to(
            &self,
            patterns: &[&str],
            request: LogRequest,
            out: &mut dyn Write,
        ) -> (Result<LogsEnd, DispatchError>, String) {
            let programs = Lookup::default();
            let mut err = Vec::new();
            let answer = logs(
                &self.fixture.ports(&programs),
                &mut Diagnostics {
                    err: &mut err,
                    log: Log::DEFAULT,
                },
                &owned(patterns),
                &request,
                out,
            );
            assert_eq!(programs.count(), 0);
            assert!(!self.fixture.interrupts.is_deferred());
            (answer, String::from_utf8(err).expect("UTF-8"))
        }

        fn script(&self, backend: Backend) -> &Mutex<Script> {
            let (_, script) = self
                .scripts
                .iter()
                .find(|(held, _)| *held == backend)
                .expect("a provider of the backend");
            script
        }

        /// The patterns and options of each `logs` call made to the provider of `backend`.
        fn calls(&self, backend: Backend) -> Vec<(Vec<String>, LogOptions)> {
            self.script(backend)
                .lock()
                .unwrap()
                .calls
                .iter()
                .filter_map(|call| match call {
                    Recorded::Logs(_, patterns, options) => {
                        Some((patterns.clone(), options.clone()))
                    }
                    _ => None,
                })
                .collect()
        }
    }

    fn request() -> LogRequest {
        LogRequest {
            tail: Tail::Last(200),
            since: None,
            until: None,
            timestamps: false,
        }
    }

    fn at(seconds: i64) -> OffsetDateTime {
        OffsetDateTime::parse("2026-01-01T00:00:00Z", &Rfc3339).expect("a time")
            + time::Duration::seconds(seconds)
    }

    fn record(env: &str, svc: &str, msg: &str, ts: Option<OffsetDateTime>) -> LogRecord {
        LogRecord {
            ts,
            env: env.to_owned(),
            svc: svc.to_owned(),
            msg: msg.to_owned(),
        }
    }

    fn api(msg: &str) -> LogRecord {
        record("alpha", "api", msg, None)
    }

    type Answered = (Vec<LogRecord>, Result<(), ProviderFailure>);

    fn answering(answer: Answered) -> Script {
        Script {
            logs: [answer].into(),
            ..Script::default()
        }
    }

    /// A sole tmux provider whose one `logs` writes `records` and succeeds.
    fn sole(records: Vec<LogRecord>) -> Active {
        Active::new(vec![(Backend::Tmux, answering((records, Ok(()))))])
    }

    /// Docker declaring the env service `db` and tmux the env service `api`, with the given scripts.
    fn split(docker: Script, tmux: Script) -> Active {
        Active::new(vec![
            (
                Backend::Docker,
                Script {
                    declared: [Ok(vec![env_service("db")])].into(),
                    ..docker
                },
            ),
            (
                Backend::Tmux,
                Script {
                    declared: [Ok(vec![env_service("api")])].into(),
                    ..tmux
                },
            ),
        ])
    }

    /// Both providers of [`split`], each writing two records of its service.
    fn two_backlogs() -> Active {
        let db = |msg| record("alpha", "db", msg, None);
        split(
            answering((vec![db("d1"), db("d2")], Ok(()))),
            answering((vec![api("t1"), api("t2")], Ok(()))),
        )
    }

    /// The failed backends with their codes, the unmatched, and the two flags.
    type Ran = (Vec<(Backend, u8)>, Vec<String>, bool, bool);

    fn ran(answer: Result<LogsEnd, DispatchError>) -> Ran {
        let Ok(LogsEnd::Ran {
            failures,
            unmatched,
            interrupted,
            closed,
        }) = answer
        else {
            panic!("not run: {answer:?}");
        };
        let failures = failures
            .into_iter()
            .map(|(backend, failure)| (backend, failure.exit))
            .collect();
        (failures, unmatched, interrupted, closed)
    }

    fn clean() -> Ran {
        (Vec::new(), Vec::new(), false, false)
    }

    #[test]
    fn a_sole_provider_gets_every_pattern_and_the_backlog_options_with_nothing_warned() {
        let active = sole(vec![api("line")]);

        let run = active.run(&["alpha/api", "ghost/api"], request());

        assert_eq!(ran(run.answer), clean());
        assert_eq!(run.out, "alpha/api | line\n");
        assert_eq!(run.err, "");
        let options = LogOptions {
            tail: Tail::Last(200),
            since: None,
            until: None,
            follow: false,
            timestamps: false,
        };
        assert_eq!(
            active.calls(Backend::Tmux),
            [(owned(&["alpha/api", "ghost/api"]), options)]
        );
    }

    #[test]
    fn the_tail_is_taken_over_both_providers_dockers_lines_first() {
        let tail = |tail| {
            let run = two_backlogs().run(&["alpha/*"], LogRequest { tail, ..request() });
            assert_eq!(ran(run.answer), clean());
            assert_eq!(run.err, "");
            run.out
        };

        assert_eq!(
            tail(Tail::Last(3)),
            "alpha/db | d2\nalpha/api | t1\nalpha/api | t2\n"
        );
        assert_eq!(
            tail(Tail::All),
            "alpha/db | d1\nalpha/db | d2\nalpha/api | t1\nalpha/api | t2\n"
        );
    }

    #[test]
    fn a_record_no_pattern_names_is_dropped_and_the_workspace_is_matched_literally() {
        let records = vec![
            record("alpha", "api", "kept", None),
            record("alpha", "web", "other service", None),
            record("beta", "api", "other env", None),
            record("workspace", "api", "workspace by glob", None),
            record("workspace", "db", "named", None),
        ];

        let run = sole(records).run(&["a*/api", "*/ap?", "workspace/db"], request());

        // `*/ap?` reaches every environment, and no glob reaches the workspace.
        assert_eq!(
            run.out,
            "alpha/api | kept\nbeta/api | other env\nworkspace/db | named\n"
        );
    }

    #[test]
    fn a_bare_pattern_keeps_every_service_of_its_scope() {
        let records = vec![api("one"), record("beta", "api", "dropped", None)];

        let run = sole(records).run(&["alpha"], request());

        assert_eq!(run.out, "alpha/api | one\n");
    }

    #[test]
    fn the_prefix_is_left_out_for_exactly_one_literal_service() {
        let out = |patterns: &[&str]| sole(vec![api("msg")]).run(patterns, request()).out;

        assert_eq!(out(&["alpha/api"]), "msg\n");
        assert_eq!(out(&["alpha/*"]), "alpha/api | msg\n");
        assert_eq!(out(&["alpha"]), "alpha/api | msg\n");
        assert_eq!(out(&["alpha/api", "alpha/api"]), "alpha/api | msg\n");
    }

    #[test]
    fn a_timestamp_is_printed_in_utc_to_the_second_and_an_absent_one_is_warned_about_once() {
        let zoned = at(0)
            .to_offset(UtcOffset::from_hms(2, 0, 0).expect("an offset"))
            .replace_nanosecond(5_000_000)
            .expect("a time");
        let records = vec![
            record("alpha", "api", "msg", Some(zoned)),
            api("one"),
            api("two"),
        ];
        let timestamps = LogRequest {
            timestamps: true,
            ..request()
        };

        let run = sole(records).run(&["alpha/*"], timestamps);

        assert_eq!(
            run.out,
            "2026-01-01T00:00:00Z alpha/api | msg\nalpha/api | one\nalpha/api | two\n"
        );
        assert_eq!(run.err, format!("{UNTIMED}\n"));
    }

    #[test]
    fn both_bounds_are_inclusive_and_an_untimed_record_is_kept_with_one_warning() {
        let timed = |msg, seconds| record("alpha", "api", msg, Some(at(seconds)));
        let records = vec![
            timed("early", -1),
            timed("first", 0),
            api("untimed"),
            api("untimed"),
            timed("last", 10),
            timed("late", 11),
        ];
        let active = sole(records);
        let bounded = LogRequest {
            since: Some(LogBound::At(at(0))),
            until: Some(LogBound::At(at(10))),
            ..request()
        };

        let run = active.run(&["alpha/api"], bounded);

        assert_eq!(run.out, "first\nuntimed\nuntimed\nlast\n");
        assert_eq!(run.err, format!("{PARTLY_BOUNDED}\n"));
        let (_, options) = &active.calls(Backend::Tmux)[0];
        assert_eq!((options.since, options.until), (Some(at(0)), Some(at(10))));
    }

    #[test]
    fn either_bound_alone_warns_that_an_untimed_record_was_kept() {
        let since = LogRequest {
            since: Some(LogBound::At(at(0))),
            ..request()
        };
        let until = LogRequest {
            until: Some(LogBound::At(at(0))),
            ..request()
        };

        for bounded in [since, until] {
            let run = sole(vec![api("untimed")]).run(&["alpha/api"], bounded);

            assert_eq!(run.out, "untimed\n", "{bounded:?}");
            assert_eq!(run.err, format!("{PARTLY_BOUNDED}\n"), "{bounded:?}");
        }
    }

    #[test]
    fn an_untimed_record_the_tail_leaves_out_warns_of_nothing() {
        let records = vec![api("untimed"), record("alpha", "api", "timed", Some(at(0)))];
        let request = LogRequest {
            tail: Tail::Last(1),
            since: Some(LogBound::At(at(0))),
            timestamps: true,
            ..request()
        };

        let run = sole(records).run(&["alpha/api"], request);

        assert_eq!(run.out, "2026-01-01T00:00:00Z timed\n");
        assert_eq!(run.err, "");
    }

    #[test]
    fn a_record_that_is_dropped_warns_of_nothing() {
        let records = vec![record("alpha", "web", "dropped", None)];
        let request = LogRequest {
            since: Some(LogBound::At(at(0))),
            timestamps: true,
            ..request()
        };

        let run = sole(records).run(&["alpha/api"], request);

        assert_eq!((run.out.as_str(), run.err.as_str()), ("", ""));
    }

    #[test]
    fn a_duration_is_resolved_against_one_reading_of_the_clock_for_every_provider() {
        let mut docker = RecordingProvider::new(
            Backend::Docker,
            Script {
                declared: [Ok(vec![env_service("db")])].into(),
                ..answering((Vec::new(), Ok(())))
            },
        );
        // The clock moves between the two calls, so a later reading would show.
        docker.logs_hook = Some(Box::new(|call| {
            call.host.sleep(Duration::from_secs(600));
        }));
        let tmux = RecordingProvider::new(
            Backend::Tmux,
            Script {
                declared: [Ok(vec![env_service("api")])].into(),
                ..answering((Vec::new(), Ok(())))
            },
        );
        let scripts = [Arc::clone(&docker.script), Arc::clone(&tmux.script)];
        let active = Active {
            fixture: Fixture::new(LOOKUP, STATE, Script::default())
                .activating(docker)
                .activating(tmux),
            scripts: [Backend::Docker, Backend::Tmux]
                .into_iter()
                .zip(scripts)
                .collect(),
        };
        let since = LogRequest {
            since: Some(LogBound::Ago(Duration::from_secs(300))),
            ..request()
        };

        let run = active.run(&["alpha/*"], since);

        assert_eq!(ran(run.answer), clean());
        let expected = OffsetDateTime::UNIX_EPOCH - time::Duration::seconds(300);
        for backend in [Backend::Docker, Backend::Tmux] {
            assert_eq!(active.calls(backend)[0].1.since, Some(expected));
        }
    }

    #[test]
    fn a_duration_past_the_representable_range_is_the_start_of_that_range() {
        let earliest = PrimitiveDateTime::MIN.assume_utc();

        for seconds in [400_000_000_000, u64::MAX] {
            let bound = LogBound::Ago(Duration::from_secs(seconds));
            assert_eq!(bound.resolve(at(0)), earliest);
        }
    }

    #[test]
    fn a_pattern_nothing_owns_is_warned_about_and_the_others_are_served() {
        let active = split(
            answering((Vec::new(), Ok(()))),
            answering((vec![api("line")], Ok(()))),
        );

        let run = active.run(&["alpha/api", "alpha/nope", "alpha/nope"], request());

        assert_eq!(
            ran(run.answer),
            (Vec::new(), owned(&["alpha/nope"]), false, false)
        );
        assert_eq!(run.out, "alpha/api | line\n");
        assert_eq!(
            run.err,
            "warning: no environment or declared service matches 'alpha/nope'\n"
        );
        assert_eq!(active.calls(Backend::Docker), []);
        assert_eq!(active.calls(Backend::Tmux)[0].0, owned(&["alpha/api"]));
    }

    #[test]
    fn unknown_scopes_and_unowned_patterns_share_one_warning_in_the_order_given() {
        let active = split(Script::default(), answering((Vec::new(), Ok(()))));

        let run = active.run(&["workspace", "ghost/api", "alpha/api"], request());

        assert_eq!(
            ran(run.answer).1,
            owned(&["workspace", "ghost/api"]),
            "{}",
            run.err
        );
        assert_eq!(
            run.err,
            "warning: no environment or declared service matches 'workspace', 'ghost/api'\n"
        );
    }

    #[test]
    fn nothing_routed_with_every_declaration_read_runs_with_no_call() {
        let active = split(Script::default(), Script::default());

        let run = active.run(&["alpha/nope"], request());

        assert_eq!(
            ran(run.answer),
            (Vec::new(), owned(&["alpha/nope"]), false, false)
        );
        assert_eq!(run.out, "");
        assert_eq!(run.err.lines().count(), 1, "{}", run.err);
    }

    fn tmux_undeclared(docker: Script) -> Active {
        Active::new(vec![
            (
                Backend::Docker,
                Script {
                    declared: [Ok(vec![workspace_service("db")])].into(),
                    ..docker
                },
            ),
            (
                Backend::Tmux,
                Script {
                    declared: [Err(failure())].into(),
                    ..Script::default()
                },
            ),
        ])
    }

    #[test]
    fn a_failed_declared_with_nothing_routed_is_unrouted_with_no_call() {
        let active = tmux_undeclared(Script::default());

        let run = active.run(&["alpha/api"], request());

        let Ok(LogsEnd::Unrouted { unmatched }) = run.answer else {
            panic!("routed: {:?}", run.answer);
        };
        assert_eq!(unmatched, owned(&["alpha/api"]));
        assert_eq!(
            run.err,
            "warning: tmux service provider — it failed\n\
             warning: no environment or declared service matches 'alpha/api'\n"
        );
        assert_eq!(active.calls(Backend::Docker), []);
        assert_eq!(active.calls(Backend::Tmux), []);
    }

    #[test]
    fn a_failed_declared_is_warned_about_once_and_the_other_provider_is_served() {
        let db = record("workspace", "db", "ready", None);
        let active = tmux_undeclared(answering((vec![db], Ok(()))));

        let run = active.run(&["workspace/db"], request());

        assert_eq!(ran(run.answer), clean());
        assert_eq!(run.out, "ready\n");
        assert_eq!(run.err, "warning: tmux service provider — it failed\n");
        assert_eq!(active.calls(Backend::Tmux), []);
    }

    #[test]
    fn a_name_two_providers_declare_is_refused_with_no_call() {
        let declaring_api = || Script {
            declared: [Ok(vec![env_service("api")])].into(),
            ..Script::default()
        };
        let active = Active::new(vec![
            (Backend::Docker, declaring_api()),
            (Backend::Tmux, declaring_api()),
        ]);

        let run = active.run(&["alpha/api"], request());

        assert!(
            matches!(run.answer, Err(DispatchError::Collision { .. })),
            "{:?}",
            run.answer
        );
        assert_eq!(run.err.lines().count(), 1, "{}", run.err);
        assert!(
            run.err.starts_with("error: the service 'api' is declared"),
            "{}",
            run.err
        );
        assert_eq!(active.calls(Backend::Docker), []);
        assert_eq!(active.calls(Backend::Tmux), []);
    }

    #[test]
    fn a_state_file_that_cannot_be_parsed_is_refused_before_any_call() {
        let active = Active::over("[env_index\n", vec![(Backend::Tmux, Script::default())]);

        let run = active.run(&["alpha/api"], request());

        assert!(
            matches!(run.answer, Err(DispatchError::Config(_))),
            "{:?}",
            run.answer
        );
        // One diagnostic, though the parse error it carries is several lines.
        assert!(run.err.starts_with("error: cannot load "), "{}", run.err);
        assert_eq!(run.err.matches("error: cannot").count(), 1, "{}", run.err);
        assert_eq!(run.out, "");
        assert_eq!(active.calls(Backend::Tmux), []);
    }

    #[test]
    fn no_active_provider_is_one_diagnostic() {
        let run = Active::new(Vec::new()).run(&["alpha/api"], request());

        assert!(
            matches!(run.answer, Ok(LogsEnd::NoProvider)),
            "{:?}",
            run.answer
        );
        assert_eq!(run.err.lines().count(), 1, "{}", run.err);
        assert!(
            run.err.contains("no service provider is active"),
            "{}",
            run.err
        );
    }

    #[test]
    fn a_removed_layout_is_refused_with_one_diagnostic() {
        let mut active = Active::new(Vec::new());
        active.fixture.files = std::mem::take(&mut active.fixture.files)
            .with("/ws/.winter/config/winter-service-tmux/config.toml", b"");

        let run = active.run(&["alpha/api"], request());

        assert!(
            matches!(run.answer, Err(DispatchError::RemovedLayout { .. })),
            "{:?}",
            run.answer
        );
        assert_eq!(run.err.lines().count(), 1, "{}", run.err);
    }

    #[test]
    fn a_failed_call_is_written_its_records_are_kept_and_its_peer_still_runs() {
        let db = record("alpha", "db", "before the failure", None);
        let active = split(
            answering((vec![db], Err(failure()))),
            answering((vec![api("line")], Ok(()))),
        );

        let run = active.run(&["alpha/*"], request());

        assert_eq!(
            ran(run.answer),
            (vec![(Backend::Docker, 3)], Vec::new(), false, false)
        );
        assert_eq!(run.out, "alpha/db | before the failure\nalpha/api | line\n");
        assert_eq!(
            run.err,
            "error: docker service provider — alpha/*: exit 3: it failed\n"
        );
    }

    #[test]
    fn an_interrupt_during_a_call_writes_nothing_more_and_calls_no_later_provider() {
        let db = record("alpha", "db", "line", None);
        let docker = Script {
            interrupting: true,
            ..answering((vec![db], Err(failure())))
        };
        let active = split(docker, Script::default());
        let timestamps = LogRequest {
            timestamps: true,
            ..request()
        };

        let run = active.run(&["alpha/*"], timestamps);

        assert_eq!(
            ran(run.answer),
            (vec![(Backend::Docker, 3)], Vec::new(), true, false)
        );
        assert_eq!((run.out.as_str(), run.err.as_str()), ("", ""));
        assert_eq!(active.calls(Backend::Tmux), []);
        assert_eq!(
            active.script(Backend::Docker).lock().unwrap().deferred,
            [true]
        );
    }

    /// A handle whose every write fails with an error of one kind.
    struct Failing(io::ErrorKind);

    impl Write for Failing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, "the handle refuses the write"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_closed_stdout_is_closed_and_says_nothing() {
        let (answer, err) = sole(vec![api("line")]).run_to(
            &["alpha/api"],
            request(),
            &mut Failing(io::ErrorKind::BrokenPipe),
        );

        assert_eq!(ran(answer), (Vec::new(), Vec::new(), false, true));
        assert_eq!(err, "");
    }

    #[test]
    fn another_failed_write_is_closed_with_its_one_diagnostic() {
        let (answer, err) = sole(vec![api("line")]).run_to(
            &["alpha/api"],
            request(),
            &mut Failing(io::ErrorKind::Other),
        );

        assert_eq!(ran(answer), (Vec::new(), Vec::new(), false, true));
        assert!(err.starts_with("error: "), "{err}");
        assert!(err.contains("the handle refuses the write"), "{err}");
    }
}
