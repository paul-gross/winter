//! The base environment of the processes the tmux provider starts, the process table, and the termination of
//! a pane's descendants.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;
use std::time::Duration;

use crate::process::{Interrupts, ProcessEnv};
use crate::programs::{Exit, Finished, OsPrograms, RunPrograms};
use crate::services::host::{ProviderHost, Signal, SignalError};
use crate::services::provider::helper_call;

/// How long descendants have to end after `TERM` before they are sent `KILL`.
const GRACE: Duration = Duration::from_secs(1);

/// The exit a program that was found but could not be run is reported with, as a shell reports it.
const NOT_RUN: Exit = Exit::Code(126);

/// The base environment: what the program port gives every child of an invocation with `snapshot`, without the
/// managed variables.
pub fn base_environment(snapshot: &ProcessEnv) -> BTreeMap<OsString, OsString> {
    OsPrograms::new(snapshot, false).composed(&helper_call(&[], Path::new("/")))
}

/// What the provider reads of the processes of the system.
pub trait ProcessTable {
    /// The direct children of `pid`.
    fn children(&self, pid: u32) -> Result<Vec<u32>, ProcessError>;
    /// The seconds `pid` has run, or `None` when it is gone.
    fn elapsed(&self, pid: u32) -> Result<Option<u64>, ProcessError>;
}

/// Why the process table could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProcessError {
    /// The program is not on the `PATH` of the base environment.
    #[error("{program} not found on PATH")]
    Missing { program: &'static str },
    /// The program failed, or could not be run.
    #[error("{program} failed (exit {}): {}", exit.number(), stderr.trim())]
    Failed {
        program: &'static str,
        exit: Exit,
        stderr: String,
    },
}

/// The process table of the system, read with `pgrep` and `ps`. The program port must be that of the
/// invocation: each call removes the managed variables from its environment, which leaves the base environment.
pub struct OsProcessTable<'a> {
    programs: &'a dyn RunPrograms,
    cwd: &'a Path,
    interrupts: Option<&'a Interrupts>,
}

impl<'a> OsProcessTable<'a> {
    /// The table read through `programs`, each program started in `cwd`, which must be an existing directory:
    /// a start in a missing one fails as a program that is not found does, and reads as
    /// [`ProcessError::Missing`].
    pub fn new(programs: &'a dyn RunPrograms, cwd: &'a Path) -> Self {
        Self {
            programs,
            cwd,
            interrupts: None,
        }
    }

    pub(super) fn for_observation(
        programs: &'a dyn RunPrograms,
        cwd: &'a Path,
        interrupts: &'a Interrupts,
    ) -> Self {
        Self {
            programs,
            cwd,
            interrupts: Some(interrupts),
        }
    }

    fn run(
        &self,
        program: &'static str,
        args: &[&str],
        pid: u32,
    ) -> Result<Finished, ProcessError> {
        let pid = pid.to_string();
        let words: Vec<&OsStr> = std::iter::once(program)
            .chain(args.iter().copied())
            .chain([pid.as_str()])
            .map(OsStr::new)
            .collect();
        let call = helper_call(&words, self.cwd);
        let result = match self.interrupts {
            Some(interrupts) => super::bounded_observation(self.programs, &call, interrupts),
            None => self.programs.run(&call),
        };
        result.map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => ProcessError::Missing { program },
            _ => ProcessError::Failed {
                program,
                exit: NOT_RUN,
                stderr: error.to_string(),
            },
        })
    }
}

impl ProcessTable for OsProcessTable<'_> {
    fn children(&self, pid: u32) -> Result<Vec<u32>, ProcessError> {
        let finished = self.run("pgrep", &["-P"], pid)?;
        match finished.exit {
            Exit::Code(0) => Ok(String::from_utf8_lossy(&finished.stdout)
                .lines()
                .filter_map(|line| decimal(line.trim()))
                .collect()),
            Exit::Code(1) => Ok(Vec::new()),
            _ => Err(failed("pgrep", finished)),
        }
    }

    fn elapsed(&self, pid: u32) -> Result<Option<u64>, ProcessError> {
        let finished = self.run("ps", &["-o", "etimes=", "-p"], pid)?;
        // `ps` also exits non-zero for a process that is gone, and then writes nothing to stderr.
        if finished.exit != Exit::Code(0) && !finished.stderr.is_empty() {
            return Err(failed("ps", finished));
        }
        Ok(decimal(String::from_utf8_lossy(&finished.stdout).trim()))
    }
}

fn failed(program: &'static str, finished: Finished) -> ProcessError {
    ProcessError::Failed {
        program,
        exit: finished.exit,
        stderr: String::from_utf8_lossy(&finished.stderr).into_owned(),
    }
}

/// The number `text` writes in decimal digits alone.
fn decimal<T: std::str::FromStr>(text: &str) -> Option<T> {
    if text.bytes().all(|byte| byte.is_ascii_digit()) {
        text.parse().ok()
    } else {
        None
    }
}

/// Every walked descendant was signalled.
#[derive(Debug)]
pub struct Terminated {
    /// Each signal that failed for a reason other than the process being gone.
    pub unsent: Vec<(u32, Signal, SignalError)>,
}

impl Terminated {
    /// One warning line for each unsent signal, for the caller to write.
    pub fn warnings(&self) -> impl Iterator<Item = String> {
        self.unsent.iter().map(|(pid, signal, error)| {
            let signal = match signal {
                Signal::Probe => "probe",
                Signal::Term => "TERM",
                Signal::Kill => "KILL",
            };
            format!("warning: could not send {signal} to process {pid}: {error}")
        })
    }
}

/// Why the descendants are not known to have been signalled.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TerminationFailure {
    /// The table could not be read: nothing is known to be stopped.
    #[error("could not read the process table: {0}")]
    Inspection(#[source] ProcessError),
    /// The operating system, which is not Linux: nothing was signalled.
    #[error("stopping processes is not supported on {0}")]
    Unsupported(&'static str),
}

/// Ends every descendant of each of `roots`, and never signals a root: `TERM`, one second of grace, then
/// `KILL` to what a second walk finds. Nothing checks for survivors.
pub fn terminate(
    table: &dyn ProcessTable,
    host: &dyn ProviderHost,
    roots: &[u32],
) -> Result<Terminated, TerminationFailure> {
    let os = host.os();
    if os != "linux" {
        return Err(TerminationFailure::Unsupported(os));
    }
    let mut unsent = Vec::new();
    signal_descendants(table, host, roots, Signal::Term, &mut unsent)?;
    host.sleep(GRACE);
    signal_descendants(table, host, roots, Signal::Kill, &mut unsent)?;
    Ok(Terminated { unsent })
}

/// Walks the descendants of every root, then sends each `signal`.
fn signal_descendants(
    table: &dyn ProcessTable,
    host: &dyn ProviderHost,
    roots: &[u32],
    signal: Signal,
    unsent: &mut Vec<(u32, Signal, SignalError)>,
) -> Result<(), TerminationFailure> {
    let mut found = Vec::new();
    for &root in roots {
        descendants(table, root, &mut found).map_err(TerminationFailure::Inspection)?;
    }
    for pid in found {
        match host.signal(pid, signal) {
            Ok(()) | Err(SignalError::NoSuchProcess) => {}
            Err(error) => unsent.push((pid, signal, error)),
        }
    }
    Ok(())
}

/// Appends the descendants of `pid` depth first, those of each child before the child.
fn descendants(
    table: &dyn ProcessTable,
    pid: u32,
    into: &mut Vec<u32>,
) -> Result<(), ProcessError> {
    for child in table.children(pid)? {
        descendants(table, child, into)?;
        into.push(child);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::programs::{Call, Program, Stdin};
    use crate::scope_env::MANAGED_NAMES;
    use crate::services::host::MemoryHost;

    const ROOT: u32 = 10;
    const A: u32 = 11;
    const B: u32 = 12;
    const C: u32 = 13;
    const D: u32 = 14;

    /// A table over a scripted tree, which records each pid whose children are asked.
    #[derive(Default)]
    struct Tree {
        children: Mutex<BTreeMap<u32, Vec<u32>>>,
        asked: Mutex<Vec<u32>>,
        /// Answered to every read once set.
        broken: Mutex<Option<ProcessError>>,
    }

    impl Tree {
        /// root → a → b, and root → c.
        fn sample() -> Self {
            let tree = Self::default();
            *tree.children.lock().expect("tree") = [(ROOT, vec![A, C]), (A, vec![B])].into();
            tree
        }
    }

    impl ProcessTable for Tree {
        fn children(&self, pid: u32) -> Result<Vec<u32>, ProcessError> {
            self.asked.lock().expect("asked").push(pid);
            if let Some(error) = self.broken.lock().expect("broken").clone() {
                return Err(error);
            }
            let children = self.children.lock().expect("tree");
            Ok(children.get(&pid).cloned().unwrap_or_default())
        }

        fn elapsed(&self, _: u32) -> Result<Option<u64>, ProcessError> {
            panic!("termination reads no uptime")
        }
    }

    fn signals(host: &MemoryHost) -> Vec<(u32, Signal)> {
        host.state.lock().expect("state").signals.clone()
    }

    /// Runs `hook` during each sleep of `host`.
    fn on_sleep(host: &MemoryHost, hook: impl Fn() + Send + Sync + 'static) {
        host.state.lock().expect("state").on_sleep = Some(Arc::new(hook));
    }

    #[test]
    fn descendants_are_termed_deepest_first_and_a_child_forked_during_the_grace_is_killed() {
        let tree = Arc::new(Tree::sample());
        let host = Arc::new(MemoryHost::default());
        let slept = Arc::new(Mutex::new(Vec::new()));
        let (forking, seen, sleeps) = (Arc::clone(&tree), Arc::downgrade(&host), slept.clone());
        on_sleep(&host, move || {
            let host = seen.upgrade().expect("host");
            sleeps.lock().expect("slept").push(signals(&host).len());
            forking.children.lock().expect("tree").insert(A, vec![B, D]);
        });

        let terminated = terminate(&*tree, &*host, &[ROOT]).expect("terminated");

        assert!(terminated.unsent.is_empty());
        assert_eq!(
            signals(&host),
            [
                (B, Signal::Term),
                (A, Signal::Term),
                (C, Signal::Term),
                (B, Signal::Kill),
                (D, Signal::Kill),
                (A, Signal::Kill),
                (C, Signal::Kill),
            ]
        );
        // One sleep, taken after the three TERMs.
        assert_eq!(*slept.lock().expect("slept"), [3]);
        assert_eq!(host.monotonic(), Duration::from_secs(1));
    }

    #[test]
    fn each_root_is_walked_in_order_and_never_signalled() {
        let tree = Tree::default();
        *tree.children.lock().expect("tree") = [(1, vec![21]), (2, vec![22])].into();
        let host = MemoryHost::default();

        terminate(&tree, &host, &[2, 1]).expect("terminated");

        assert_eq!(
            signals(&host),
            [
                (22, Signal::Term),
                (21, Signal::Term),
                (22, Signal::Kill),
                (21, Signal::Kill),
            ]
        );
    }

    #[test]
    fn a_process_that_is_gone_is_ignored() {
        let tree = Tree::sample();
        let host = MemoryHost::default();
        host.state.lock().expect("state").signal_results.insert(
            (B, Signal::Term),
            Box::new(|| Err(SignalError::NoSuchProcess)),
        );

        let terminated = terminate(&tree, &host, &[ROOT]).expect("terminated");

        assert!(terminated.unsent.is_empty());
        assert_eq!(signals(&host).len(), 6);
    }

    #[test]
    fn a_signal_that_cannot_be_sent_is_kept_and_does_not_fail_the_call() {
        let tree = Tree::sample();
        let host = MemoryHost::default();
        {
            let mut state = host.state.lock().expect("state");
            state.signal_results.insert(
                (A, Signal::Kill),
                Box::new(|| Err(SignalError::NotPermitted)),
            );
            state.signal_results.insert(
                (C, Signal::Term),
                Box::new(|| Err(SignalError::Other(io::Error::other("refused")))),
            );
        }

        let terminated = terminate(&tree, &host, &[ROOT]).expect("terminated");

        assert!(matches!(
            terminated.unsent[..],
            [
                (C, Signal::Term, SignalError::Other(_)),
                (A, Signal::Kill, SignalError::NotPermitted),
            ]
        ));
        assert_eq!(signals(&host).len(), 6, "the other signals are still sent");
    }

    #[test]
    fn a_warning_names_the_pid_the_signal_and_the_error() {
        let terminated = Terminated {
            unsent: vec![
                (
                    7,
                    Signal::Term,
                    SignalError::Other(io::Error::other("busy")),
                ),
                (8, Signal::Kill, SignalError::NotPermitted),
            ],
        };

        assert_eq!(
            terminated.warnings().collect::<Vec<_>>(),
            [
                "warning: could not send TERM to process 7: busy",
                "warning: could not send KILL to process 8: signalling the process is not permitted",
            ]
        );
    }

    #[test]
    fn a_table_that_cannot_be_read_signals_nothing() {
        let tree = Tree::sample();
        let error = ProcessError::Missing { program: "pgrep" };
        *tree.broken.lock().expect("broken") = Some(error.clone());
        let host = MemoryHost::default();

        let failure = terminate(&tree, &host, &[ROOT]).expect_err("unreadable");

        assert_eq!(failure, TerminationFailure::Inspection(error));
        assert!(signals(&host).is_empty());
        assert_eq!(host.monotonic(), Duration::ZERO);
    }

    #[test]
    fn a_failure_of_the_second_walk_is_an_inspection_failure() {
        let tree = Arc::new(Tree::sample());
        let host = MemoryHost::default();
        let error = ProcessError::Failed {
            program: "pgrep",
            exit: Exit::Code(2),
            stderr: "bad".to_owned(),
        };
        let (breaking, broken) = (Arc::clone(&tree), error.clone());
        on_sleep(&host, move || {
            *breaking.broken.lock().expect("broken") = Some(broken.clone());
        });

        let failure = terminate(&*tree, &host, &[ROOT]).expect_err("unreadable");

        assert_eq!(failure, TerminationFailure::Inspection(error));
        assert_eq!(
            signals(&host),
            [(B, Signal::Term), (A, Signal::Term), (C, Signal::Term)]
        );
    }

    #[test]
    fn a_system_that_is_not_linux_is_neither_read_nor_signalled() {
        let tree = Tree::sample();
        let host = MemoryHost::default();
        host.state.lock().expect("state").os = "macos";

        let failure = terminate(&tree, &host, &[ROOT]).expect_err("unsupported");

        assert_eq!(failure, TerminationFailure::Unsupported("macos"));
        assert!(tree.asked.lock().expect("asked").is_empty());
        assert!(signals(&host).is_empty());
        assert_eq!(host.monotonic(), Duration::ZERO);
    }

    /// What one call of the port was given.
    #[derive(Debug, PartialEq, Eq)]
    struct Started {
        program: Program,
        args: Vec<String>,
        cwd: std::path::PathBuf,
        env: usize,
        remove: Vec<String>,
        stdin: Stdin,
        timeout: Option<Duration>,
    }

    /// A program port that records each call and gives it the next scripted answer.
    #[derive(Default)]
    struct Recording {
        started: Mutex<Vec<Started>>,
        answers: Mutex<VecDeque<io::Result<Finished>>>,
    }

    impl RunPrograms for Recording {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let text = |word: &&OsStr| word.to_string_lossy().into_owned();
            self.started.lock().expect("started").push(Started {
                program: call.program,
                args: call.args.iter().map(text).collect(),
                cwd: call.cwd.to_owned(),
                env: call.env.len(),
                remove: call.remove.iter().map(text).collect(),
                stdin: call.stdin,
                timeout: call.timeout,
            });
            self.answers
                .lock()
                .expect("answers")
                .pop_front()
                .expect("a scripted answer")
        }
    }

    fn answering(answer: io::Result<Finished>) -> Recording {
        let programs = Recording::default();
        programs.answers.lock().expect("answers").push_back(answer);
        programs
    }

    fn ended(code: i32, stdout: &str, stderr: &str) -> io::Result<Finished> {
        Ok(Finished {
            exit: Exit::Code(code),
            stdout: stdout.into(),
            stderr: stderr.into(),
        })
    }

    fn children(answer: io::Result<Finished>) -> Result<Vec<u32>, ProcessError> {
        let programs = answering(answer);
        OsProcessTable::new(&programs, Path::new("/ws")).children(7)
    }

    fn elapsed(answer: io::Result<Finished>) -> Result<Option<u64>, ProcessError> {
        let programs = answering(answer);
        OsProcessTable::new(&programs, Path::new("/ws")).elapsed(7)
    }

    #[test]
    fn pgrep_and_ps_are_started_by_name_with_the_base_environment() {
        let programs = answering(ended(1, "", ""));
        programs
            .answers
            .lock()
            .expect("answers")
            .push_back(ended(0, "5\n", ""));
        let table = OsProcessTable::new(&programs, Path::new("/ws"));
        table.children(7).expect("children");
        table.elapsed(8).expect("elapsed");

        let started = |args: &[&str]| Started {
            program: Program::Argv,
            args: args.iter().map(|&arg| arg.to_owned()).collect(),
            cwd: "/ws".into(),
            env: 0,
            remove: MANAGED_NAMES.map(str::to_owned).to_vec(),
            stdin: Stdin::Null,
            timeout: None,
        };
        assert_eq!(
            *programs.started.lock().expect("started"),
            [
                started(&["pgrep", "-P", "7"]),
                started(&["ps", "-o", "etimes=", "-p", "8"]),
            ]
        );
    }

    #[test]
    fn pgrep_answers_the_pids_it_prints_and_exit_1_is_no_children() {
        assert_eq!(children(ended(0, "11\n12\n", "")), Ok(vec![11, 12]));
        assert_eq!(children(ended(1, "", "")), Ok(Vec::new()));
    }

    #[test]
    fn pgrep_exit_2_fails_with_its_exit_and_stderr() {
        assert_eq!(
            children(ended(2, "", "bad option\n")),
            Err(ProcessError::Failed {
                program: "pgrep",
                exit: Exit::Code(2),
                stderr: "bad option\n".to_owned(),
            })
        );
    }

    #[test]
    fn ps_answers_the_seconds_it_prints_and_none_for_anything_else() {
        assert_eq!(elapsed(ended(0, "     42\n", "")), Ok(Some(42)));
        for stdout in ["", "\n", "+4", "-4", "1:02"] {
            assert_eq!(elapsed(ended(0, stdout, "")), Ok(None), "{stdout:?}");
        }
        assert_eq!(
            elapsed(ended(1, "", "")),
            Ok(None),
            "a process that is gone"
        );
    }

    #[test]
    fn ps_exit_1_with_stderr_fails() {
        assert_eq!(
            elapsed(ended(1, "", "unknown keyword\n")),
            Err(ProcessError::Failed {
                program: "ps",
                exit: Exit::Code(1),
                stderr: "unknown keyword\n".to_owned(),
            })
        );
    }

    #[test]
    fn a_program_that_is_not_found_is_missing() {
        let not_found = || Err(io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(
            children(not_found()),
            Err(ProcessError::Missing { program: "pgrep" })
        );
        assert_eq!(
            elapsed(not_found()),
            Err(ProcessError::Missing { program: "ps" })
        );
    }

    #[test]
    fn a_program_that_cannot_be_run_fails_with_the_error() {
        let denied = Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"));
        assert_eq!(
            children(denied),
            Err(ProcessError::Failed {
                program: "pgrep",
                exit: NOT_RUN,
                stderr: "denied".to_owned(),
            })
        );
    }

    #[test]
    fn the_base_environment_holds_every_name_but_the_managed_ones() {
        let others = ["HOME", "PATH", "WINTER_OTHER", "GIT_SSH_COMMAND"];
        let snapshot = ProcessEnv::from_vars(
            MANAGED_NAMES
                .into_iter()
                .chain(others)
                .map(|name| (name.into(), "set".into())),
        );

        let base = base_environment(&snapshot);

        let mut expected = others.map(OsString::from);
        expected.sort();
        assert_eq!(base.into_keys().collect::<Vec<_>>(), expected);
    }
}
