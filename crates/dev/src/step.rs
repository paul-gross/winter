//! Steps: the child processes a driver command runs, each in its own process group and bounded by a deadline.

use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// One child process of a driver command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// The name the summary line spells the step with.
    pub name: &'static str,
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

/// How long one step may run before its process group is killed and the step is failed.
pub const STEP_DEADLINE: Duration = Duration::from_secs(15 * 60);

/// How often a running step is checked for its exit, its deadline, and an interrupt.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Set by the signal handler once SIGINT or SIGTERM has arrived.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn record_interrupt(_signal: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Makes SIGINT and SIGTERM end the running step instead of the driver: a step runs in its own process group,
/// which a signal sent to the driver's group does not reach, so the driver has to kill it itself.
pub(crate) fn watch_interrupts() {
    let handler = record_interrupt as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: `record_interrupt` is an `extern "C" fn(c_int)`, the type a signal handler has, and it is
        // async-signal-safe: its whole body is one atomic store.
        unsafe { libc::signal(signal, handler) };
    }
}

/// How one step ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Passed,
    /// It exited unsuccessfully, outran the deadline, or could not start.
    Failed,
    /// SIGINT or SIGTERM arrived while it ran; its process group was killed.
    Interrupted,
}

/// Runs `step` to its end, to `deadline`, or to an interrupt, whichever comes first. The child inherits the
/// driver's environment and its stdout and stderr; it reads no input.
pub(crate) fn run_step(step: &Step, deadline: Duration, err: &mut dyn Write) -> Outcome {
    let spawned = Command::new(&step.program)
        .args(&step.args)
        .stdin(Stdio::null())
        .process_group(0)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            let _ = writeln!(
                err,
                "{}: cannot start {}: {error}",
                step.name,
                step.program.display()
            );
            return Outcome::Failed;
        }
    };

    match wait(&mut child, deadline) {
        Waited::Exited(status) if status.success() => Outcome::Passed,
        Waited::Exited(_) => Outcome::Failed,
        Waited::Interrupted => Outcome::Interrupted,
        Waited::TimedOut => {
            let _ = writeln!(
                err,
                "{}: killed after running for {} seconds",
                step.name,
                deadline.as_secs()
            );
            Outcome::Failed
        }
        Waited::Failed(error) => {
            let _ = writeln!(err, "{}: cannot wait for the step: {error}", step.name);
            Outcome::Failed
        }
    }
}

/// How waiting for a child ended. Every end but an exit has killed the child's process group.
enum Waited {
    Exited(ExitStatus),
    TimedOut,
    Interrupted,
    Failed(std::io::Error),
}

/// Waits for `child`, the leader of its own process group, to exit, to `deadline`, or to an interrupt.
fn wait(child: &mut Child, deadline: Duration) -> Waited {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Waited::Exited(status),
            Ok(None) => {}
            Err(error) => {
                kill_group(child);
                return Waited::Failed(error);
            }
        }
        if INTERRUPTED.load(Ordering::SeqCst) {
            kill_group(child);
            return Waited::Interrupted;
        }
        if started.elapsed() >= deadline {
            kill_group(child);
            return Waited::TimedOut;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// What a finished captured child left.
#[derive(Debug)]
pub(crate) struct Captured {
    pub success: bool,
    /// How it ended, for a failure line: `exit status: 1`, for one.
    pub status: String,
    pub stdout: String,
    pub stderr: String,
}

/// The most of each output stream [`run_captured`] keeps.
const CAPTURE_LIMIT: u64 = 1 << 20;

/// Runs `program` with `args` to its end, to `deadline`, or to an interrupt, in its own process group, with its
/// output captured. The child reads no input. `env` of `Some` is the child's whole environment; `None` leaves it
/// the driver's. `cwd` of `Some` is its working directory. The error says why it did not finish: it could not
/// start, outran the deadline, or was interrupted.
pub(crate) fn run_captured(
    program: &Path,
    args: &[OsString],
    env: Option<&[(OsString, OsString)]>,
    cwd: Option<&Path>,
    deadline: Duration,
) -> Result<Captured, String> {
    let name = program.display();
    let sink =
        || tempfile::tempfile().map_err(|e| format!("cannot capture the output of {name}: {e}"));
    let (out, err) = (sink()?, sink()?);
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(
            out.try_clone()
                .map_err(|e| format!("cannot capture {name}: {e}"))?,
        )
        .stderr(
            err.try_clone()
                .map_err(|e| format!("cannot capture {name}: {e}"))?,
        )
        .process_group(0);
    if let Some(env) = env {
        command.env_clear().envs(env.iter().map(|(k, v)| (k, v)));
    }
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start {name}: {e}"))?;
    let status = match wait(&mut child, deadline) {
        Waited::Exited(status) => status,
        Waited::TimedOut => {
            return Err(format!(
                "{name} was killed after running for {} seconds",
                deadline.as_secs()
            ));
        }
        Waited::Interrupted => return Err(format!("{name} was interrupted")),
        Waited::Failed(e) => return Err(format!("cannot wait for {name}: {e}")),
    };
    let read = |mut file: std::fs::File| {
        let mut bytes = Vec::new();
        let _ = file.seek(SeekFrom::Start(0));
        let _ = file.take(CAPTURE_LIMIT).read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    };
    Ok(Captured {
        success: status.success(),
        status: status.to_string(),
        stdout: read(out),
        stderr: read(err),
    })
}

/// Kills every process of the group `child` leads, then reaps `child`.
fn kill_group(child: &mut Child) {
    let group = child.id() as libc::pid_t;
    // SAFETY: `kill` takes two integers and touches no memory. The child was started as the leader of a new
    // process group and has not been reaped, so its id still names that group and no other.
    unsafe { libc::kill(-group, libc::SIGKILL) };
    let _ = child.wait();
}

/// Runs all of `steps` in order, each bounded by `deadline`, a later one whether or not an earlier one failed,
/// and writes the summary line of the gate `name` to `err`. Returns 0 when every step passed and 1 otherwise.
///
/// An interrupt fails the running step and ends the run: the steps after it do not start.
pub fn run_steps(name: &str, steps: &[Step], deadline: Duration, err: &mut dyn Write) -> u8 {
    let mut failed = Vec::new();
    for step in steps {
        match run_step(step, deadline, err) {
            Outcome::Passed => {}
            Outcome::Failed => failed.push(step.name),
            Outcome::Interrupted => {
                failed.push(step.name);
                break;
            }
        }
    }

    if failed.is_empty() {
        let _ = writeln!(err, "gate {name}: ok");
        0
    } else {
        let _ = writeln!(err, "gate {name}: failed: {}", failed.join(", "));
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scratch::Scratch;

    /// A step that runs `script` with `/bin/sh`; `argument` is the script's `$1`.
    fn shell(name: &'static str, script: &str, argument: &std::path::Path) -> Step {
        Step {
            name,
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                script.into(),
                "sh".into(),
                argument.as_os_str().to_owned(),
            ],
        }
    }

    fn group_is_alive(group: libc::pid_t) -> bool {
        // SAFETY: `kill` takes two integers and touches no memory; signal 0 delivers nothing.
        unsafe { libc::kill(-group, 0) == 0 }
    }

    #[test]
    fn all_steps_passing_is_ok() {
        let scratch = Scratch::new("steps-ok");
        let steps = [
            shell("first", "exit 0", scratch.path()),
            shell("second", "exit 0", scratch.path()),
        ];
        let mut err = Vec::new();

        let code = run_steps("full", &steps, STEP_DEADLINE, &mut err);

        assert_eq!(code, 0);
        assert_eq!(String::from_utf8(err).unwrap(), "gate full: ok\n");
    }

    #[test]
    fn a_failed_step_is_named_and_the_steps_after_it_still_run() {
        let scratch = Scratch::new("steps-failed");
        let marker = scratch.path().join("third-ran");
        let steps = [
            shell("first", "exit 0", &marker),
            shell("second", "exit 3", &marker),
            shell("third", ": > \"$1\"", &marker),
        ];
        let mut err = Vec::new();

        let code = run_steps("slice", &steps, STEP_DEADLINE, &mut err);

        assert_eq!(code, 1);
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "gate slice: failed: second\n"
        );
        assert!(marker.exists());
    }

    #[test]
    fn every_failed_step_is_named_in_order() {
        let scratch = Scratch::new("steps-two-failed");
        let steps = [
            shell("first", "exit 1", scratch.path()),
            shell("second", "exit 0", scratch.path()),
            shell("third", "exit 1", scratch.path()),
        ];
        let mut err = Vec::new();

        let code = run_steps("slice", &steps, STEP_DEADLINE, &mut err);

        assert_eq!(code, 1);
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "gate slice: failed: first, third\n"
        );
    }

    #[test]
    fn a_step_that_cannot_start_is_failed() {
        let scratch = Scratch::new("steps-no-program");
        let steps = [Step {
            name: "absent",
            program: scratch.path().join("no-such-program"),
            args: Vec::new(),
        }];
        let mut err = Vec::new();

        let code = run_steps("slice", &steps, STEP_DEADLINE, &mut err);

        assert_eq!(code, 1);
        let err = String::from_utf8(err).unwrap();
        assert_eq!(err.lines().last(), Some("gate slice: failed: absent"));
    }

    #[test]
    fn a_step_past_its_deadline_is_failed_and_its_process_group_is_killed() {
        let scratch = Scratch::new("steps-deadline");
        let group_file = scratch.path().join("group");
        // The shell leads the step's process group, so its own id is the group's; the sleep it starts in the
        // background is a second member that outlives a kill of the shell alone.
        let steps = [shell(
            "slow",
            "echo $$ > \"$1\"; sleep 60 & wait",
            &group_file,
        )];
        let mut err = Vec::new();

        let started = Instant::now();
        let code = run_steps("slice", &steps, Duration::from_secs(1), &mut err);

        assert_eq!(code, 1);
        assert!(started.elapsed() < Duration::from_secs(30));
        let err = String::from_utf8(err).unwrap();
        assert_eq!(err.lines().last(), Some("gate slice: failed: slow"));

        let group: libc::pid_t = std::fs::read_to_string(&group_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // The shell is reaped by the driver; the killed sleep is reaped by whichever process adopted it, which
        // can take a moment, and until then it still counts as a member.
        let waited = Instant::now();
        while group_is_alive(group) && waited.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(POLL_INTERVAL);
        }
        assert!(!group_is_alive(group));
    }

    #[test]
    fn a_captured_child_keeps_its_output_and_only_the_environment_it_is_given() {
        let scratch = Scratch::new("captured");
        let env = [(OsString::from("ONLY"), OsString::from("this"))];

        let done = run_captured(
            Path::new("/bin/sh"),
            &["-c".into(), "echo \"$ONLY:$HOME\"; pwd >&2; exit 3".into()],
            Some(&env),
            Some(scratch.path()),
            STEP_DEADLINE,
        )
        .unwrap();

        assert!(!done.success);
        assert_eq!(done.stdout, "this:\n");
        assert_eq!(done.stderr.trim(), scratch.path().to_str().unwrap());
    }

    #[test]
    fn a_captured_child_past_its_deadline_is_an_error() {
        let error = run_captured(
            Path::new("/bin/sh"),
            &["-c".into(), "sleep 60".into()],
            None,
            None,
            Duration::from_secs(1),
        )
        .unwrap_err();

        assert!(
            error.contains("killed after running for 1 seconds"),
            "{error}"
        );
    }
}
