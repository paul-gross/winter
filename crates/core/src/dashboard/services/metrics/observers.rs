use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::{History, Processes, Usage, call, docker, ended, linux, panes, run};
use crate::dashboard::services::{INTERVAL, Row, Snapshot};
use crate::dashboard::work::{Work, WorkKind, WorkerPorts};
use crate::services::provider::{Backend, State};

const PERIOD: Duration = Duration::from_millis(200);

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Target {
    backend: Backend,
    scope: String,
    name: String,
    handle: String,
    since: Option<String>,
    session: Option<String>,
}

impl Target {
    fn from_row(row: &Row) -> Option<Self> {
        let handle = match row.backend {
            Backend::Docker => row.status.runtime_id.as_ref(),
            _ => row.status.handle.as_ref(),
        }
        .filter(|handle| !handle.is_empty())?;
        if row.status.state != State::Running
            || row.foreign
            || !row.can_sample()
            || row.unavailable.is_some()
            || (row.backend == Backend::ProcessCompose && !matches!(handle.parse::<u32>(), Ok(1..)))
        {
            return None;
        }
        Some(Self {
            backend: row.backend,
            scope: row.scope.clone(),
            name: row.status.name.clone(),
            handle: handle.clone(),
            since: row.status.since.clone(),
            session: row.session.clone(),
        })
    }
}

type Rows = BTreeMap<Target, usize>;
type Shared<T> = Arc<Mutex<T>>;
type Samples = HashMap<String, (Duration, Usage)>;
type Roots = BTreeMap<Target, u32>;

fn lock<T>(cell: &Mutex<T>) -> MutexGuard<'_, T> {
    cell.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
pub(in crate::dashboard::services) struct Observers {
    active: bool,
    changed: bool,
    root: PathBuf,
    units: Arc<linux::Settings>,
    local: Local,
    containers: Rows,
    charts: BTreeMap<Target, History>,
    stats: Shared<Samples>,
    retry: Duration,
}

#[derive(Default)]
struct Local {
    rows: Rows,
    discovery: Duration,
    due: Duration,
    panes: Shared<Roots>,
    history: Arc<BTreeMap<Target, Shared<linux::History>>>,
    latest: Shared<BTreeMap<Target, (u32, Duration, Usage)>>,
}

impl Observers {
    pub fn active(&self) -> bool {
        self.active
    }

    pub fn history(&self, row: &Row) -> Option<&History> {
        self.charts.get(&Target::from_row(row)?)
    }

    pub fn changed(&mut self) {
        self.changed = true;
    }

    pub fn stop(&mut self, id: u64, work: &mut Work<'_, '_>) -> bool {
        let active = self.pause(id, work);
        self.charts.clear();
        active
    }

    /// Leave computed chart history in place, but release the host samplers and their mailboxes.
    pub fn pause(&mut self, id: u64, work: &mut Work<'_, '_>) -> bool {
        if !self.active {
            return false;
        }
        work.cancel(id, WorkKind::DockerStats);
        work.cancel(id, WorkKind::ServiceDiscovery);
        work.cancel(id, WorkKind::ServiceUsage);
        *self = Self {
            root: std::mem::take(&mut self.root),
            charts: std::mem::take(&mut self.charts),
            units: self.units.clone(),
            ..Self::default()
        };
        true
    }

    pub fn reconcile(&mut self, id: u64, data: &Snapshot, work: &mut Work<'_, '_>) {
        let mut containers = Rows::new();
        let mut local = Rows::new();
        for (i, row) in data.rows.iter().enumerate() {
            let Some(target) = Target::from_row(row) else {
                continue;
            };
            let rows = match row.backend {
                Backend::Docker => &mut containers,
                _ => &mut local,
            };
            rows.insert(target, i);
        }
        // Row indices can move on any status refresh; only identity changes invalidate samples.
        let same_root = self.root == data.root;
        self.charts.retain(|target, _| {
            same_root && (local.contains_key(target) || containers.contains_key(target))
        });
        for target in local.keys().chain(containers.keys()) {
            self.charts.entry(target.clone()).or_default();
        }
        if !same_root || !self.containers.keys().eq(containers.keys()) {
            // Snapshot before cancellation: the old stream clears its own mailbox on exit.
            let mut retained = Samples::new();
            if same_root {
                let stats = lock(&self.stats);
                for target in containers.keys() {
                    if self.containers.contains_key(target)
                        && let Some(sample) = stats.get(&target.handle)
                    {
                        retained.insert(target.handle.clone(), sample.clone());
                    }
                }
                // A handle shared with a newly admitted identity needs a fresh reading.
                for target in containers
                    .keys()
                    .filter(|t| !self.containers.contains_key(*t))
                {
                    retained.remove(&target.handle);
                }
            }
            work.cancel(id, WorkKind::DockerStats);
            self.stats = Arc::new(Mutex::new(retained));
            self.retry = Duration::ZERO;
        }
        if !same_root || !self.local.rows.keys().eq(local.keys()) {
            work.cancel(id, WorkKind::ServiceDiscovery);
            work.cancel(id, WorkKind::ServiceUsage);
            let mut next = Local::default();
            if same_root {
                let mut panes = lock(&self.local.panes).clone();
                panes.retain(|target, _| local.contains_key(target));
                next.panes = Arc::new(Mutex::new(panes));
                let mut latest = lock(&self.local.latest).clone();
                latest.retain(|target, _| local.contains_key(target));
                next.latest = Arc::new(Mutex::new(latest));
                next.history = std::mem::take(&mut self.local.history);
            }
            // Keep process baselines without waiting on a worker reading /proc.
            let history = Arc::make_mut(&mut next.history);
            history.retain(|target, _| local.contains_key(target));
            for target in local.keys() {
                history.entry(target.clone()).or_default();
            }
            self.local = next;
        }
        self.root.clone_from(&data.root);
        self.containers = containers;
        self.local.rows = local;
        self.active = true;
        self.changed = false;
    }

    pub fn tick(
        &mut self,
        id: u64,
        now: Duration,
        data: &mut Snapshot,
        work: &mut Work<'_, '_>,
    ) -> bool {
        if !self.active || self.changed {
            self.reconcile(id, data, work);
        }
        if !self.containers.is_empty()
            && now >= self.retry
            && work.vacant(id, WorkKind::DockerStats)
        {
            let root = self.root.clone();
            let handles = self.containers.keys().map(|t| t.handle.clone()).collect();
            let stats = self.stats.clone();
            self.retry = now + INTERVAL;
            work.start(
                id,
                WorkKind::DockerStats,
                "dashboard docker stats",
                move |ports, _| {
                    stream(ports, &root, handles, &stats);
                    lock(&stats).clear();
                    ended()
                },
            );
        }
        if !self.local.rows.is_empty() {
            self.local.schedule(id, now, &self.root, &self.units, work);
        }
        let mut changed = false;
        let stats = lock(&self.stats);
        for (target, &i) in &self.containers {
            let sample = stats
                .get(&target.handle)
                .filter(|(at, _)| now.saturating_sub(*at) < INTERVAL);
            data.rows[i].sample_at = sample.map(|(at, _)| *at);
            changed |= apply(&mut data.rows[i].usage, sample.map(|(_, usage)| usage));
        }
        drop(stats);
        let panes = lock(&self.local.panes);
        let latest = lock(&self.local.latest);
        for (target, &i) in &self.local.rows {
            let sample = latest.get(target).filter(|(pid, at, _)| {
                (target.backend != Backend::Tmux || panes.get(target) == Some(pid))
                    && now.saturating_sub(*at) < INTERVAL + Duration::from_secs(2)
            });
            data.rows[i].pid = panes.get(target).copied().or_else(|| sample.map(|s| s.0));
            data.rows[i].sample_at = sample.map(|s| s.1);
            changed |= apply(&mut data.rows[i].usage, sample.map(|s| &s.2));
        }
        drop(latest);
        drop(panes);
        // Record even when the formatted values are unchanged: the sample's
        // timestamp, not a repaint or a change in magnitude, advances history.
        for (target, &i) in self.local.rows.iter().chain(&self.containers) {
            if let Some(chart) = self.charts.get_mut(target) {
                let row = &data.rows[i];
                chart.record(now, row.pid, row.sample_at.zip(row.usage.as_ref()));
            }
        }
        changed
    }
}

fn apply(slot: &mut Option<Usage>, usage: Option<&Usage>) -> bool {
    let changed = match (slot.as_ref(), usage) {
        (Some(old), Some(new)) => old.cpu != new.cpu || old.ram != new.ram,
        (None, None) => false,
        _ => true,
    };
    *slot = usage.cloned();
    changed
}

fn stream(ports: &WorkerPorts<'_>, root: &Path, mut handles: Vec<String>, stats: &Mutex<Samples>) {
    if (ports.cancelled)() {
        return;
    }
    handles.sort_unstable();
    handles.dedup();
    let mut args: Vec<_> = [
        "docker",
        "stats",
        "--no-trunc",
        "--format",
        "{{json .}}",
        "--",
    ]
    .iter()
    .map(OsStr::new)
    .collect();
    args.extend(handles.iter().map(OsStr::new));
    let _ = ports
        .programs
        .stream_until(&call(&args, root), ports.cancelled, &mut |line| {
            // Docker can wrap each JSON row in terminal cursor and erase sequences.
            let row = line.iter().position(|&b| b == b'{').and_then(|start| {
                let end = line.iter().rposition(|&b| b == b'}')?;
                line.get(start..=end)
            });
            let Some(row) = row else {
                return;
            };
            let Ok(json) = serde_json::from_slice::<serde_json::Value>(row) else {
                return;
            };
            let Some(handle) = ["Container", "Name", "ID"].iter().find_map(|key| {
                let value = json.get(*key)?.as_str()?;
                handles
                    .binary_search_by(|h| h.as_str().cmp(value))
                    .ok()
                    .map(|i| &handles[i])
            }) else {
                return;
            };
            if let Some(usage) = docker(&json) {
                lock(stats).insert(handle.clone(), (ports.host.monotonic(), usage));
            } else {
                lock(stats).remove(handle);
            }
        });
}

impl Local {
    fn schedule(
        &mut self,
        id: u64,
        now: Duration,
        root: &Path,
        units: &Arc<linux::Settings>,
        work: &mut Work<'_, '_>,
    ) {
        if now >= self.discovery
            && work.vacant(id, WorkKind::ServiceDiscovery)
            && self.rows.keys().any(|t| t.backend == Backend::Tmux)
        {
            self.discovery = now + INTERVAL;
            let root = root.to_owned();
            let targets: Vec<_> = self
                .rows
                .keys()
                .filter(|t| t.backend == Backend::Tmux)
                .cloned()
                .collect();
            let found = self.panes.clone();
            work.start(
                id,
                WorkKind::ServiceDiscovery,
                "dashboard pane discovery",
                move |ports, _| {
                    let panes = panes(ports, &root);
                    let roots = targets
                        .into_iter()
                        .filter_map(|t| {
                            let pid = panes.get(&(t.scope.clone(), t.handle.clone()))?;
                            Some((t, *pid))
                        })
                        .collect();
                    *lock(&found) = roots;
                    ended()
                },
            );
        }
        if now < self.due || !work.vacant(id, WorkKind::ServiceUsage) {
            return;
        }
        let mut roots = lock(&self.panes).clone();
        for target in self
            .rows
            .keys()
            .filter(|t| t.backend == Backend::ProcessCompose)
        {
            if let Ok(pid) = target.handle.parse() {
                roots.insert(target.clone(), pid);
            }
        }
        if roots.is_empty() {
            lock(&self.latest).clear();
            return;
        }
        let linux = work.linux();
        let period = PERIOD;
        // Preserve the cadence across small UI delays, skipping missed frames.
        self.due = if !self.due.is_zero() && now.saturating_sub(self.due) < period {
            self.due + period
        } else {
            now + period
        };
        let root = root.to_owned();
        let units = units.clone();
        let latest = self.latest.clone();
        let history = self.history.clone();
        work.start(
            id,
            WorkKind::ServiceUsage,
            "dashboard service usage",
            move |ports, _| {
                let mut samples = BTreeMap::new();
                if !linux {
                    if let Some(output) =
                        run(ports, &root, &["ps", "-A", "-o", "pid=,ppid=,pcpu=,rss="])
                    {
                        let table = Processes::parse(&output);
                        for (target, &pid) in &roots {
                            if let Some(usage) =
                                table.tree(pid, target.backend == Backend::ProcessCompose)
                            {
                                samples.insert(target.clone(), (pid, now, usage));
                            }
                        }
                    }
                } else if let Some(units) = units.load(ports, &root) {
                    for (target, &pid) in &roots {
                        let Some(tree) = history.get(target) else {
                            continue;
                        };
                        let mut tree = lock(tree);
                        if let Some(usage) = tree.sample(
                            ports,
                            &units,
                            pid,
                            target.backend == Backend::ProcessCompose,
                        ) {
                            samples.insert(target.clone(), (pid, now, usage));
                        }
                    }
                }
                *lock(&latest) = samples;
                ended()
            },
        );
    }
}
