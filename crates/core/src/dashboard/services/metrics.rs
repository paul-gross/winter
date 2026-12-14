//! One process-table snapshot and one Docker sample per refresh, keyed only by provider handles.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use super::{Snapshot, Update};
use crate::dashboard::work::{Outcome, WorkerPorts};
use crate::programs::{Call, Exit, Group, Program, Stdin};
use crate::services::provider::{Backend, State};
use crate::services::tmux::{MARK_SCOPE, MARK_WORKSPACE, SOCKET};

#[derive(Clone)]
pub(crate) struct Usage {
    pub cpu: String,
    pub ram: String,
}

pub(super) struct Batch {
    docker: HashMap<String, usize>,
    panes: HashMap<(String, String), usize>,
    processes: Vec<(usize, u32, bool)>,
}

impl Batch {
    pub fn new(snapshot: &Snapshot) -> Option<Self> {
        let mut batch = Self {
            docker: HashMap::new(),
            panes: HashMap::new(),
            processes: Vec::new(),
        };
        for (i, row) in snapshot.rows.iter().enumerate() {
            let Some(handle) = &row.status.handle else {
                continue;
            };
            if row.status.state != State::Running || row.foreign || !row.sample || handle.is_empty()
            {
                continue;
            }
            match row.backend {
                Backend::Docker => {
                    batch.docker.insert(handle.clone(), i);
                }
                Backend::Tmux => {
                    batch.panes.insert((row.scope.clone(), handle.clone()), i);
                }
                Backend::ProcessCompose => {
                    if let Ok(pid @ 1..) = handle.parse() {
                        batch.processes.push((i, pid, true));
                    }
                }
            }
        }
        (!batch.docker.is_empty() || !batch.panes.is_empty() || !batch.processes.is_empty())
            .then_some(batch)
    }

    pub fn sample(self, ports: &WorkerPorts<'_>, root: &Path) -> Outcome {
        let mut samples = Vec::new();
        let run = |args: &[&str], seconds| {
            if (ports.cancelled)() {
                return None;
            }
            let result = ports
                .programs
                .run(&Call {
                    program: Program::Argv,
                    args: &args.iter().map(OsStr::new).collect::<Vec<_>>(),
                    cwd: root,
                    timeout: Some(Duration::from_secs(seconds)),
                    env: &[("LC_ALL".as_ref(), "C".as_ref())],
                    remove: &[],
                    stdin: Stdin::Null,
                    group: Group::Own,
                    interrupts: None,
                })
                .ok()?;
            (result.exit == Exit::Code(0))
                .then(|| String::from_utf8(result.stdout).ok())
                .flatten()
        };
        let mut roots = self.processes;
        if !self.panes.is_empty() {
            // tmux replaces literal tabs under LC_ALL=C. Split printable separators from
            // the right so an owner path containing a pipe still has to match in full.
            let format = format!(
                "#{{{MARK_WORKSPACE}}}|#{{{MARK_SCOPE}}}|#{{session_name}}:#{{window_index}}.#{{pane_index}}|#{{pane_pid}}"
            );
            let workspace = ports.files.resolve(root);
            if let Some(output) = run(
                &["tmux", "-L", SOCKET, "list-panes", "-a", "-F", &format],
                1,
            ) {
                for line in output.lines() {
                    let mut fields = line.rsplitn(4, '|');
                    if let (Some(pid), Some(handle), Some(scope), Some(owner)) =
                        (fields.next(), fields.next(), fields.next(), fields.next())
                        && workspace.to_str() == Some(owner)
                        && let Some(&i) = self.panes.get(&(scope.to_string(), handle.to_string()))
                        && let Ok(pid @ 1..) = pid.parse()
                    {
                        roots.push((i, pid, false));
                    }
                }
            }
        }
        if !roots.is_empty()
            && let Some(output) = run(&["ps", "-A", "-o", "pid=,ppid=,pcpu=,rss="], 2)
        {
            let table = Processes::parse(&output);
            for (index, pid, include_root) in roots {
                if let Some(usage) = table.tree(pid, include_root) {
                    samples.push((index, usage));
                }
            }
        }
        if !self.docker.is_empty() {
            let mut args = vec![
                "docker",
                "stats",
                "--no-stream",
                "--no-trunc",
                "--format",
                "{{json .}}",
                "--",
            ];
            args.extend(self.docker.keys().map(String::as_str));
            if let Some(output) = run(&args, 4) {
                samples.extend(output.lines().filter_map(|line| docker(line, &self.docker)));
            }
        }
        Outcome::Services(Update::Metrics(samples))
    }
}

fn docker(line: &str, handles: &HashMap<String, usize>) -> Option<(usize, Usage)> {
    let json: serde_json::Value = serde_json::from_str(line).ok()?;
    let index = ["Container", "Name", "ID"]
        .iter()
        .find_map(|key| handles.get(json.get(key)?.as_str()?))?;
    let cpu = json["CPUPerc"].as_str()?;
    percent(cpu.strip_suffix('%')?)?;
    let ram = json["MemUsage"].as_str()?.split_once('/')?.0.trim();
    let units = ram.find(char::is_alphabetic)?;
    let bytes = ram[..units].trim().parse::<f64>().ok()?;
    // A stopped container may still yield Docker's placeholder `0B / 0B`.
    if !bytes.is_finite() || bytes <= 0.0 || !ram[units..].chars().all(|c| c.is_ascii_alphabetic())
    {
        return None;
    }
    Some((
        *index,
        Usage {
            cpu: cpu.to_owned(),
            ram: ram.to_owned(),
        },
    ))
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
        (rss > 0).then(|| Usage {
            cpu: format!("{cpu:.1}%"),
            ram: if rss < 1024 {
                format!("{rss} KiB")
            } else {
                format!("{:.1} MiB", rss as f64 / 1024.0)
            },
        })
    }
}
