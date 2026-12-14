//! Read only the selected trees, including children spawned by non-leader threads.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use super::{Usage, WorkerPorts, run};
use crate::services::host::ProviderHost;

pub(super) struct Units {
    ticks: u64,
    page: u64,
}

#[derive(Default)]
pub(super) struct Settings {
    ticks: OnceLock<Option<u64>>,
    page: OnceLock<Option<u64>>,
}

impl Settings {
    pub fn load(&self, ports: &WorkerPorts<'_>, root: &Path) -> Option<Units> {
        let get = |slot: &OnceLock<Option<u64>>, name| {
            if let Some(value) = slot.get() {
                return *value;
            }
            let value = run(ports, root, &["getconf", name])
                .and_then(|output| output.trim().parse::<u64>().ok())
                .filter(|value| *value > 0);
            if value.is_some() || !(ports.cancelled)() {
                let _ = slot.set(value);
            }
            value
        };
        Some(Units {
            ticks: get(&self.ticks, "CLK_TCK")?,
            page: get(&self.page, "PAGESIZE")?,
        })
    }
}

struct Stat {
    parent: u32,
    started: u64,
    ticks: u64,
    pages: u64,
}

fn stat(host: &dyn ProviderHost, pid: u32) -> Option<Stat> {
    let raw = host.read(Path::new(&format!("/proc/{pid}/stat"))).ok()?;
    // comm can contain parentheses, newlines and non-UTF-8 bytes.
    let end = raw.iter().rposition(|&b| b == b')')?;
    let mut fields = std::str::from_utf8(&raw[end + 1..]).ok()?.split_ascii_whitespace();
    let parent = fields.nth(1)?.parse().ok()?; // field 4 after state
    let user: u64 = fields.nth(9)?.parse().ok()?; // 14
    let system = fields.next()?.parse().ok()?;
    let started = fields.nth(6)?.parse().ok()?; // 22
    let pages = fields.nth(1)?.parse().ok()?; // 24
    Some(Stat {
        parent,
        started,
        ticks: user.checked_add(system)?,
        pages,
    })
}

#[derive(Default)]
pub(super) struct History {
    root: Option<(u32, u64)>,
    previous: HashMap<u32, (u64, u64)>,
    at: Option<Duration>,
    window: VecDeque<(Duration, u64)>,
}

impl History {
    pub fn sample(&mut self, ports: &WorkerPorts<'_>, units: &Units, pid: u32, include: bool) -> Option<Usage> {
        let host = ports.host;
        let root = stat(host, pid)?;
        if self.root.is_some_and(|(old, _)| old != pid) {
            *self = Self::default();
        }
        // Pin a root for the lifetime of this provider instance. A recycled PID
        // is not evidence that a different process belongs to the same service.
        if *self.root.get_or_insert((pid, root.started)) != (pid, root.started) {
            return None;
        }
        let now = host.monotonic();
        let mut current = HashMap::new();
        let mut stack = vec![(pid, root)];
        let mut pages = 0u64;
        let mut ticks = 0u64;
        while let Some((id, process)) = stack.pop() {
            if (ports.cancelled)() {
                return None;
            }
            if current.insert(id, (process.started, process.ticks)).is_some() {
                continue;
            }
            if include || id != pid {
                pages = pages.checked_add(process.pages)?;
                if let Some(&(start, old)) = self.previous.get(&id)
                    && start == process.started
                {
                    ticks = ticks.checked_add(process.ticks.checked_sub(old)?)?;
                }
            }
            let task = Path::new("/proc").join(id.to_string()).join("task");
            for tid in host.list_dir(&task).ok()? {
                if (ports.cancelled)() {
                    return None;
                }
                let Ok(bytes) = host.read(&task.join(tid).join("children")) else {
                    continue; // Threads can exit during enumeration.
                };
                for child in std::str::from_utf8(&bytes).ok()?.split_ascii_whitespace() {
                    let child = child.parse().ok()?;
                    if let Some(info) = stat(host, child)
                        && info.parent == id && info.started >= process.started
                    {
                        stack.push((child, info));
                    }
                }
            }
        }
        if stat(host, pid)?.started != self.root?.1 {
            return None;
        }
        self.previous = current;
        if let Some(elapsed) = self.at.replace(now).and_then(|last| now.checked_sub(last))
            && !elapsed.is_zero() && elapsed <= Duration::from_secs(1) && pages > 0
        {
            self.window.push_back((elapsed, ticks));
            if self.window.len() > 5 {
                self.window.pop_front();
            }
        } else {
            self.window.clear();
        }
        let kib = pages.checked_mul(units.page)? / 1024;
        if kib == 0 {
            return None;
        }
        let seconds: f64 = self.window.iter().map(|(dt, _)| dt.as_secs_f64()).sum();
        let cpu = if seconds > 0.0 {
            let total: f64 = self.window.iter().map(|(_, delta)| *delta as f64).sum();
            format!("{:.1}%", 100.0 * total / units.ticks as f64 / seconds)
        } else {
            "—".to_owned()
        };
        Some(Usage {
            cpu,
            ram: if kib < 1024 {
                format!("{kib} KiB")
            } else {
                format!("{:.1} MiB", kib as f64 / 1024.0)
            },
        })
    }
}
