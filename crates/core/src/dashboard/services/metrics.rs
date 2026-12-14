//! Session-wide observers. Each target set owns its mailbox, so a draining worker
//! cannot publish into a replacement even if the same handle reappears.

mod linux;
mod observers;

pub(super) use observers::Observers;

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use super::Update;
use crate::dashboard::work::{Outcome, WorkerPorts};
use crate::programs::{Call, Exit, Group, Program, Stdin};
use crate::services::tmux::{MARK_SCOPE, MARK_WORKSPACE, SOCKET};

#[derive(Clone, PartialEq)]
pub(crate) struct Usage {
    pub cpu: String,
    pub ram: String,
    cpu_percent: Option<f64>,
    memory_bytes: f64,
}

impl Usage {
    fn process(cpu_percent: Option<f64>, kib: u64) -> Option<Self> {
        (kib > 0).then(|| Self {
            cpu: cpu_percent.map_or_else(|| "—".to_owned(), |cpu| format!("{cpu:.1}%")),
            ram: if kib < 1024 {
                format!("{kib} KiB")
            } else {
                format!("{:.1} MiB", kib as f64 / 1024.0)
            },
            cpu_percent,
            memory_bytes: kib as f64 * 1024.0,
        })
    }
}

/// The inventory and detail read the same provider observations. Retain only
/// per-second peaks, and never treat an absent CPU baseline as zero.
#[derive(Default)]
pub(super) struct History {
    pub(super) points: VecDeque<(u64, [Option<f64>; 2])>,
    pid: Option<u32>,
    latest: Option<Duration>,
}

impl History {
    fn record(&mut self, now: Duration, pid: Option<u32>, sample: Option<(Duration, &Usage)>) {
        if pid.is_some() && pid != self.pid {
            self.points.clear();
            self.latest = None;
            self.pid = pid;
        }
        while self
            .points
            .front()
            .is_some_and(|(sec, _)| now.as_secs().saturating_sub(*sec) >= 60)
        {
            self.points.pop_front();
        }
        let Some((at, usage)) = sample else { return };
        if self.latest.is_some_and(|previous| at <= previous) {
            return;
        }
        self.latest = Some(at);
        let values = [usage.cpu_percent, Some(usage.memory_bytes)];
        if let Some((sec, peak)) = self.points.back_mut()
            && *sec == at.as_secs()
        {
            for (slot, value) in peak.iter_mut().zip(values) {
                if let Some(n) = value {
                    *slot = Some(slot.unwrap_or_default().max(n));
                }
            }
        } else {
            if self.points.len() == 60 {
                self.points.pop_front();
            }
            self.points.push_back((at.as_secs(), values));
        }
    }
}

fn bytes(value: &str) -> Option<f64> {
    let i = value.find(char::is_alphabetic)?;
    let n = value[..i].trim().parse::<f64>().ok()?;
    let factor = match &value[i..] {
        "B" => 1.,
        "KiB" => 1024.,
        "MiB" => 1024_f64.powi(2),
        "GiB" => 1024_f64.powi(3),
        "TiB" => 1024_f64.powi(4),
        "kB" | "KB" => 1000.,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        _ => return None,
    };
    let bytes = n * factor;
    (bytes.is_finite() && bytes > 0.0).then_some(bytes)
}

fn ended() -> Outcome {
    Outcome::Services(Update::ObserverEnded)
}

fn call<'a>(args: &'a [&'a OsStr], root: &'a Path) -> Call<'a> {
    Call {
        program: Program::Argv,
        args,
        cwd: root,
        timeout: None,
        env: &[],
        remove: &[],
        stdin: Stdin::Null,
        group: Group::Own,
        interrupts: None,
    }
}

fn run(ports: &WorkerPorts<'_>, root: &Path, args: &[&str]) -> Option<String> {
    if (ports.cancelled)() {
        return None;
    }
    let args: Vec<_> = args.iter().map(OsStr::new).collect();
    let result = ports
        .programs
        .run(&Call {
            env: &[("LC_ALL".as_ref(), "C".as_ref())],
            timeout: Some(Duration::from_secs(2)),
            ..call(&args, root)
        })
        .ok()?;
    (result.exit == Exit::Code(0))
        .then(|| String::from_utf8(result.stdout).ok())
        .flatten()
}

fn panes(ports: &WorkerPorts<'_>, root: &Path) -> HashMap<(String, String), u32> {
    let mut panes = HashMap::new();
    let format = format!(
        "#{{{MARK_WORKSPACE}}}|#{{{MARK_SCOPE}}}|#{{session_name}}:#{{window_index}}.#{{pane_index}}|#{{pane_pid}}"
    );
    let workspace = ports.files.resolve(root);
    let args = ["tmux", "-L", SOCKET, "list-panes", "-a", "-F", &format];
    for line in run(ports, root, &args).unwrap_or_default().lines() {
        // Split from the right so a workspace path containing a pipe must match in full.
        let mut fields = line.rsplitn(4, '|');
        if let (Some(pid), Some(handle), Some(scope), Some(owner)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
            && workspace.to_str() == Some(owner)
            && let Ok(pid @ 1..) = pid.parse()
        {
            panes.insert((scope.to_owned(), handle.to_owned()), pid);
        }
    }
    panes
}

fn docker(json: &serde_json::Value) -> Option<Usage> {
    let cpu = json["CPUPerc"].as_str()?;
    let cpu_percent = percent(cpu.strip_suffix('%')?)?;
    let ram = json["MemUsage"].as_str()?.split_once('/')?.0.trim();
    // A stopped container may still yield Docker's placeholder `0B / 0B`.
    let memory_bytes = bytes(ram)?;
    Some(Usage {
        cpu: cpu.to_owned(),
        ram: ram.to_owned(),
        cpu_percent: Some(cpu_percent),
        memory_bytes,
    })
}

fn percent(text: &str) -> Option<f64> {
    text.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n >= 0.0)
}

#[derive(Default)]
struct Processes {
    children: HashMap<u32, Vec<u32>>,
    values: HashMap<u32, (f64, u64)>,
}

impl Processes {
    fn parse(output: &str) -> Self {
        let mut table = Self::default();
        for line in output.lines() {
            let mut fields = line.split_whitespace();
            let (Some(pid), Some(parent), Some(cpu), Some(rss)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if let (Ok(pid), Ok(parent)) = (pid.parse(), parent.parse()) {
                table.children.entry(parent).or_default().push(pid);
                if let (Some(cpu), Ok(rss)) = (percent(cpu), rss.parse()) {
                    table.values.insert(pid, (cpu, rss));
                }
            }
        }
        table
    }

    /// Exclude tmux's login shell. A vanished root or incomplete subtree has no trustworthy total.
    fn tree(&self, root: u32, include_root: bool) -> Option<Usage> {
        let mut stack = vec![root];
        let mut seen = HashSet::new();
        let (mut cpu, mut rss) = (0.0, 0u64);
        while let Some(pid) = stack.pop() {
            if !seen.insert(pid) {
                return None;
            }
            let &(usage, kib) = self.values.get(&pid)?;
            if include_root || pid != root {
                cpu += usage;
                rss = rss.checked_add(kib)?;
            }
            if let Some(children) = self.children.get(&pid) {
                stack.extend(children);
            }
        }
        Usage::process(Some(cpu), rss)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn charts_use_the_sample_value_without_round_tripping_through_display_text() {
        let mut history = History::default();
        let at = Duration::from_secs(1);
        let reading = Usage::process(None, 1030).unwrap();
        assert_eq!(
            (reading.cpu.as_str(), reading.ram.as_str()),
            ("—", "1.0 MiB")
        );
        history.record(at, Some(42), Some((at, &reading)));
        assert_eq!(history.points[0], (1, [None, Some(1_054_720.0)]));

        let later = at + Duration::from_millis(200);
        let reading = Usage::process(Some(2.78), 1024).unwrap();
        history.record(later, Some(42), Some((later, &reading)));
        assert_eq!(history.points[0], (1, [Some(2.78), Some(1_054_720.0)]));

        history.record(later, Some(43), None);
        assert!(history.points.is_empty());
    }
}
