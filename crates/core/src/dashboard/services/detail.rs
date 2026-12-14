//! A drilldown owns one logical target. Provider instances and their mailboxes
//! can be replaced without changing the table's selection.

mod charts;
mod view;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use super::{Backend, KeyCode, Outcome, Row, Snapshot, State, Update, Work, WorkKind, actions, clean, logs, metrics};
use crate::services::declarations::HealthKind;

pub(super) struct Config {
    directory: String,
    command: String,
    check: &'static str,
}

impl Config {
    pub(super) fn new(cwd: Option<&str>, cmd: &str, health: Option<HealthKind>) -> Self {
        // Never expand declarations or copy shell arguments, assignments, URLs,
        // log patterns or health scripts into the dashboard.
        let directory = match cwd {
            None | Some("") => ".".to_owned(),
            Some(path) if path.chars().all(|c| c.is_ascii_alphanumeric() || "/._- ".contains(c)) => clean(path),
            _ => "[redacted]".to_owned(),
        };
        let mut words = cmd.split_whitespace();
        let command = match words.next() {
            None => "interactive".to_owned(),
            Some(word) if word.chars().all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c)) => {
                let program = word.rsplit('/').next().unwrap_or_default();
                if words.next().is_some() {
                    format!("{program} …")
                } else {
                    clean(program)
                }
            }
            _ => "[redacted]".to_owned(),
        };
        let check = match health {
            Some(HealthKind::Url) => "HTTP · URL hidden",
            Some(HealthKind::Cmd) => "command · hidden",
            Some(HealthKind::Log) => "log · pattern hidden",
            Some(HealthKind::Uptime) => "uptime",
            None => "none",
        };
        Self { directory, command, check }
    }
}

#[derive(PartialEq, Eq)]
struct Instance {
    handle: Option<String>,
    since: Option<String>,
    session: Option<String>,
    state: State,
}

impl From<&Row> for Instance {
    fn from(row: &Row) -> Self {
        Self {
            handle: row.status.handle.clone(),
            since: row.status.since.clone(),
            session: row.session.clone(),
            state: row.status.state,
        }
    }
}

type Lines = VecDeque<String>;

#[derive(Default)]
struct Tail {
    output: Arc<Mutex<Lines>>,
    paused: Option<Lines>,
    top: usize,
    page: usize,
    horizontal: u16,
    started: bool,
    following: Option<bool>,
    total: usize,
    visible: Vec<String>,
}

impl Tail {
    fn changed(&mut self) -> bool {
        if self.paused.is_some() {
            return false;
        }
        let following = self.started.then(|| Arc::strong_count(&self.output) > 1);
        let changed = self.following != following;
        self.following = following;
        let Ok(lines) = self.output.try_lock() else {
            return changed;
        };
        // The bounded mailbox rolls over without changing length. Compare only the live page.
        let page = lines.iter().skip(lines.len().saturating_sub(self.page));
        if self.total == lines.len() && page.clone().eq(&self.visible) {
            return changed;
        }
        self.total = lines.len();
        self.visible = page.cloned().collect();
        true
    }
}

#[derive(Default, PartialEq)]
struct Reading {
    pid: Option<u32>,
    usage: Option<metrics::Usage>,
    peak: Option<(u64, [Option<f64>; 2])>,
}

pub(super) struct Detail {
    root: PathBuf,
    scope: String,
    backend: Backend,
    name: String,
    replica: bool,
    instance: Instance,
    tail: Tail,
    reading: Reading,
}

impl Detail {
    pub(super) fn new(data: &Snapshot, row: &Row) -> Self {
        let mut detail = Self {
            root: data.root.clone(),
            scope: row.scope.clone(),
            backend: row.backend,
            name: row.status.name.clone(),
            replica: false,
            instance: row.into(),
            tail: Tail::default(),
            reading: Reading::default(),
        };
        detail.replica = data.rows.iter().filter(|r| detail.matches(r)).count() > 1;
        detail
    }

    fn matches(&self, row: &Row) -> bool {
        self.scope == row.scope && self.backend == row.backend && self.name == row.status.name
    }

    pub(super) fn changed(
        &mut self,
        data: &Snapshot,
        metrics: &metrics::Observers,
        last: Duration,
        now: Duration,
    ) -> bool {
        let Some(row) = self.row(data) else {
            return false;
        };
        let reading = Reading {
            pid: row.pid,
            usage: row.usage.clone(),
            peak: metrics.history(row).and_then(|history| history.points.back().copied()),
        };
        // Time shifts the chart even if the latest value stays constant.
        let advancing = last.as_secs() != now.as_secs()
            && (reading.peak.is_some()
                || (row.status.state == State::Running && row.status.since.is_some()));
        let changed = self.reading != reading;
        self.reading = reading;
        self.tail.changed() || changed || advancing
    }

    fn can_stream(&self, row: &Row) -> bool {
        !self.replica && row.declared && !row.foreign && row.unavailable.is_none()
            && actions::literal(&self.scope) && actions::literal(&self.name)
    }

    pub(super) fn row<'a>(&self, data: &'a Snapshot) -> Option<&'a Row> {
        if data.root != self.root {
            return None;
        }
        let mut matches = data.rows.iter().filter(|row| self.matches(row)
            && (!self.replica || row.status.handle == self.instance.handle));
        let row = matches.next()?;
        matches.next().is_none().then_some(row)
    }

    pub(super) fn stop(&mut self, id: u64, work: &mut Work<'_, '_>) {
        if self.tail.started {
            work.cancel(id, WorkKind::ServiceLogs);
        }
        if self.tail.started || self.tail.paused.is_some() || self.tail.horizontal != 0 {
            self.tail = Tail::default();
        }
    }

    pub(super) fn reconcile(&mut self, id: u64, data: &Snapshot, stale: bool, work: &mut Work<'_, '_>) {
        let Some(row) = self.row(data).filter(|r| !stale && !r.foreign && r.unavailable.is_none()) else {
            self.stop(id, work);
            return;
        };
        let instance = Instance::from(row);
        if self.instance != instance || (!row.declared && self.tail.started) {
            self.stop(id, work);
            self.instance = instance;
        }
    }

    pub(super) fn tick(&mut self, id: u64, data: &Snapshot, work: &mut Work<'_, '_>) {
        let Some(row) = self.row(data).filter(|r| !r.foreign && r.unavailable.is_none()) else {
            return;
        };
        if let Ok(mut output) = self.tail.output.try_lock() {
            let excess = output.len().saturating_sub(1000);
            output.drain(..excess);
        }
        // The stream API selects a service, not an individual replica.
        if !self.can_stream(row) || self.tail.started || !work.vacant(id, WorkKind::ServiceLogs) {
            return;
        }
        self.tail.started = true;
        let output = self.tail.output.clone();
        let root = self.root.clone();
        let scope = self.scope.clone();
        let backend = self.backend;
        let name = self.name.clone();
        work.start(id, WorkKind::ServiceLogs, "dashboard service logs", move |ports, _| {
            logs::stream(ports, &root, &scope, backend, &name, &output);
            Outcome::Services(Update::ObserverEnded)
        });
    }

    pub(super) fn navigate(&mut self, key: KeyCode) {
        let tail = &mut self.tail;
        match key {
            KeyCode::Left => tail.horizontal = tail.horizontal.saturating_sub(8),
            KeyCode::Right => tail.horizontal = tail.horizontal.saturating_add(8),
            KeyCode::End | KeyCode::Char('f') => tail.paused = None,
            KeyCode::Up | KeyCode::Char('k') | KeyCode::PageUp | KeyCode::Home
            | KeyCode::Down | KeyCode::Char('j') | KeyCode::PageDown => {
                let page = tail.page.max(1);
                if tail.paused.is_none() {
                    let lines = tail.output.lock().unwrap_or_else(PoisonError::into_inner);
                    tail.top = lines.len().saturating_sub(page);
                    tail.paused = Some(lines.clone());
                }
                let last = tail.paused.as_ref().map_or(0, Lines::len).saturating_sub(page);
                tail.top = match key {
                    KeyCode::Home => 0,
                    KeyCode::PageUp => tail.top.saturating_sub(page),
                    KeyCode::PageDown => (tail.top + page).min(last),
                    KeyCode::Up | KeyCode::Char('k') => tail.top.saturating_sub(1),
                    _ => (tail.top + 1).min(last),
                };
            }
            _ => {}
        }
    }
}
