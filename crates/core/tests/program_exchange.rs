//! The program port's one-shot exchange against stand-in scripts in an isolated tree: literal argv and cwd, request
//! delivery and EOF, concurrent drains, the bounds, and teardown of the owned session group, witnessed by a FIFO.

#[macro_use]
#[path = "support/contained.rs"]
mod contained;
#[path = "support/programs.rs"]
mod programs;

use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use winter_workspace_core::{
    Exchange, ExchangeLimits, ExchangeOutcome, ExchangeRefusal, Exchanged, Exit, OsPrograms,
    RunPrograms,
};
use winter_workspace_test_support::TempTree;

const MIB: usize = 1 << 20;

const LIMITS: ExchangeLimits = ExchangeLimits {
    request: MIB,
    reply: MIB,
    deadline: Duration::from_secs(10),
    grace: Duration::from_millis(500),
};

fn setup() -> (TempTree, OsPrograms) {
    let tree = TempTree::new().expect("tree");
    let programs = programs::pinned(&tree);
    (tree, programs)
}

/// Writes the stand-in `name` under the tree's `tmp/` and answers its path.
fn stand_in(tree: &TempTree, name: &str, body: &str) -> std::path::PathBuf {
    let path = tree.root().join("tmp").join(name);
    tree.executable(&path, &format!("#!/bin/sh\n{body}\n"))
        .expect("stand-in");
    path
}

fn exchange(
    programs: &OsPrograms,
    args: &[&OsStr],
    cwd: &Path,
    request: &[u8],
    limits: ExchangeLimits,
    cancel: &(dyn Fn() -> bool + Sync),
) -> (Exchanged, Duration) {
    let started = Instant::now();
    let exchanged = programs.exchange(&Exchange {
        args,
        cwd,
        env: &[],
        remove: &[],
        request,
        limits,
        cancel,
    });
    (exchanged, started.elapsed())
}

fn request(len: usize) -> Vec<u8> {
    (0..len).map(|i| b'a' + (i % 26) as u8).collect()
}

#[test]
fn the_program_gets_its_literal_argv_its_cwd_and_the_whole_request_then_eof() {
    let (tree, programs) = setup();
    stand_in(
        &tree,
        "echoing",
        r#"printf '%s\n' "$@" > argv; pwd > cwd; cat > got; printf '{"ok":true}'"#,
    );
    let cwd = tree.root().join("tmp");
    let args = [
        OsStr::new("./echoing"),
        OsStr::new("a b"),
        OsStr::new("$HOME"),
        OsStr::new(""),
        OsStr::new("*"),
    ];
    let request = br#"{"version":1,"kind":"action"}"#;

    let (exchanged, _) = exchange(&programs, &args, &cwd, request, LIMITS, &|| false);

    assert_eq!(exchanged.outcome, ExchangeOutcome::Success, "{exchanged:?}");
    assert_eq!(exchanged.reply, br#"{"ok":true}"#);
    let read = |name: &str| std::fs::read(cwd.join(name)).expect(name);
    assert_eq!(read("argv"), b"a b\n$HOME\n\n*\n");
    assert_eq!(read("cwd"), format!("{}\n", cwd.display()).into_bytes());
    // `cat` ended, so the request was closed after its last byte.
    assert_eq!(read("got"), request);
}

#[test]
fn both_outputs_drain_while_the_request_is_written() {
    let (tree, programs) = setup();
    // Each output alone overfills its pipe before the program reads any input: a sequential pump would deadlock.
    stand_in(
        &tree,
        "chatty",
        "head -c 524288 /dev/zero; head -c 524288 /dev/zero >&2; cat > got",
    );
    let cwd = tree.root().join("tmp");
    let request = request(MIB);

    let (exchanged, took) = exchange(
        &programs,
        &[OsStr::new("./chatty")],
        &cwd,
        &request,
        LIMITS,
        &|| false,
    );

    assert_eq!(exchanged.outcome, ExchangeOutcome::Success);
    assert_eq!(exchanged.reply.len(), 524_288);
    assert_eq!(
        (exchanged.stdout_bytes, exchanged.stderr_bytes),
        (524_288, 524_288)
    );
    assert_eq!(std::fs::read(cwd.join("got")).expect("got"), request);
    assert!(took < Duration::from_secs(5), "{took:?}");
}

#[test]
fn stdout_past_the_cap_is_a_limit_with_no_reply() {
    let (tree, programs) = setup();
    stand_in(&tree, "flood", "head -c 1048577 /dev/zero");

    let (exchanged, _) = exchange(
        &programs,
        &[OsStr::new("./flood")],
        &tree.root().join("tmp"),
        b"{}",
        LIMITS,
        &|| false,
    );

    assert_eq!(exchanged.outcome, ExchangeOutcome::Limit);
    assert!(exchanged.reply.is_empty());
    assert!(exchanged.stdout_bytes > MIB as u64);
}

#[test]
fn a_program_that_closes_stdin_early_and_exits_zero_leaves_incomplete_input() {
    let (tree, programs) = setup();
    stand_in(&tree, "closer", "exec 0<&-; printf '{}'; exit 0");

    let (exchanged, _) = exchange(
        &programs,
        &[OsStr::new("./closer")],
        &tree.root().join("tmp"),
        &request(MIB),
        LIMITS,
        &|| false,
    );

    assert_eq!(exchanged.outcome, ExchangeOutcome::IncompleteInput);
    assert!(exchanged.reply.is_empty());
}

#[test]
fn a_nonzero_exit_is_answered_with_its_status() {
    let (tree, programs) = setup();
    stand_in(&tree, "failing", "cat > /dev/null; echo oops >&2; exit 3");

    let (exchanged, _) = exchange(
        &programs,
        &[OsStr::new("./failing")],
        &tree.root().join("tmp"),
        b"{}",
        LIMITS,
        &|| false,
    );

    assert_eq!(exchanged.outcome, ExchangeOutcome::Exit(Exit::Code(3)));
    assert_eq!(exchanged.stderr_bytes, 5);
    assert!(exchanged.reply.is_empty());
}

#[test]
fn a_missing_program_is_a_launch_error_and_an_oversized_request_starts_nothing() {
    let (tree, programs) = setup();
    let cwd = tree.root().join("tmp");
    let (missing, _) = exchange(
        &programs,
        &[OsStr::new("./absent")],
        &cwd,
        b"{}",
        LIMITS,
        &|| false,
    );
    assert_eq!(
        missing.outcome,
        ExchangeOutcome::LaunchError(io::ErrorKind::NotFound)
    );

    stand_in(&tree, "marker", ": > started");
    let (oversized, _) = exchange(
        &programs,
        &[OsStr::new("./marker")],
        &cwd,
        &request(MIB + 1),
        LIMITS,
        &|| false,
    );
    assert_eq!(
        oversized.outcome,
        ExchangeOutcome::Refused(ExchangeRefusal::Request)
    );
    assert!(!cwd.join("started").exists());
}

#[test]
fn the_program_leads_a_new_session_without_a_controlling_terminal() {
    let (tree, programs) = setup();
    stand_in(
        &tree,
        "session",
        "read -r _ _ _ _ _ session _ < /proc/$$/stat; \
         if (: < /dev/tty) 2>/dev/null; then tty=opened; else tty=refused; fi; \
         echo \"$$ $session $tty\"",
    );

    let (exchanged, _) = exchange(
        &programs,
        &[OsStr::new("./session")],
        &tree.root().join("tmp"),
        b"",
        LIMITS,
        &|| false,
    );

    assert_eq!(exchanged.outcome, ExchangeOutcome::Success);
    let reply = String::from_utf8(exchanged.reply).expect("utf-8");
    let words: Vec<&str> = reply.split_whitespace().collect();
    assert_eq!(words[0], words[1], "the program leads its own session");
    assert_ne!(
        words[1],
        rustix::process::getsid(None)
            .expect("own session")
            .as_raw_nonzero()
            .to_string()
    );
    assert_eq!(words[2], "refused");
}

/// Removing the file releases an escaped fixture, on every way out of its owner, unwind included.
struct Release(std::path::PathBuf);

impl Drop for Release {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A FIFO only the fixture's writers hold: after readiness, EOF shows that every one of them is gone.
struct Witness(std::fs::File);

impl Witness {
    fn open(tree: &TempTree, programs: &OsPrograms) -> Self {
        let mkfifo = stand_in(tree, "mkfifo-witness", "mkfifo witness");
        let (made, _) = exchange(
            programs,
            &[mkfifo.as_os_str()],
            &tree.root().join("tmp"),
            b"",
            LIMITS,
            &|| false,
        );
        assert_eq!(made.outcome, ExchangeOutcome::Success);
        let path = tree.root().join("tmp/witness");
        let anchor = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("anchor");
        let reader = std::fs::File::open(&path).expect("reader");
        rustix::io::ioctl_fionbio(&reader, true).expect("nonblocking");
        drop(anchor);
        Self(reader)
    }

    /// Consumes the `writers` readiness bytes, within a bounded time.
    fn ready(&mut self, writers: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut remaining = writers;
        while remaining != 0 {
            let mut byte = [0];
            match self.0.read(&mut byte) {
                Ok(1) => remaining -= 1,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                other => panic!("readiness: {other:?}"),
            }
            assert!(Instant::now() < deadline, "fixture writers ready");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits, within a bounded time, for EOF: every writer has ended.
    fn ended(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.0.read(&mut [0]) {
                Ok(0) => return,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                other => panic!("witness EOF: {other:?}"),
            }
            assert!(
                Instant::now() < deadline,
                "fixture writers must close witness"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

// A leader and one descendant, each holding the witness and the outputs; both wait for termination, not a fixed
// stall. `ready` appears once both have announced themselves.
const HELD: &str = "exec 3<>witness; printf r >&3; \
    sh -c 'printf r >&3; : > ready; while :; do sleep 0.01; done' &";

// As `HELD`, with a descendant that ignores SIGTERM, so only the SIGKILL after the grace ends it.
const STUBBORN: &str = "exec 3<>witness; printf r >&3; \
    sh -c 'trap \"\" TERM; printf r >&3; : > ready; while :; do sleep 0.01; done' &";

// A descendant that leaves the group and session with the outputs. It lives until the test removes `control`.
const ESCAPED: &str = "exec 3<>witness; printf r >&3; \
    setsid sh -c 'printf r >&3; : > ready; while [ -f control ]; do sleep 0.01; done' &";

case!(
    a_backed_up_request_left_unread_ends_at_the_deadline_with_the_group_gone,
    deadline_fixture,
    {
        let (tree, programs) = setup();
        let mut witness = Witness::open(&tree, &programs);
        stand_in(&tree, "stalled", &format!("{STUBBORN} wait"));
        let limits = ExchangeLimits {
            deadline: Duration::from_secs(1),
            ..LIMITS
        };

        let (exchanged, took) = exchange(
            &programs,
            &[OsStr::new("./stalled")],
            &tree.root().join("tmp"),
            &request(MIB),
            limits,
            &|| false,
        );

        assert_eq!(exchanged.outcome, ExchangeOutcome::Deadline);
        // The deadline, then the whole grace the SIGTERM-proof descendant takes.
        assert!(took >= Duration::from_millis(1500), "{took:?}");
        assert!(took < Duration::from_secs(4), "{took:?}");
        witness.ready(2);
        witness.ended();
    }
);

case!(
    a_cancelled_exchange_tears_down_its_group_and_is_reaped,
    cancel_fixture,
    {
        let (tree, programs) = setup();
        let mut witness = Witness::open(&tree, &programs);
        stand_in(&tree, "waiting", &format!("{STUBBORN} wait"));
        let ready = tree.root().join("tmp/ready");
        let seen = AtomicBool::new(false);
        let cancel = || {
            let now = ready.exists();
            seen.store(now, Ordering::Relaxed);
            now
        };

        let (exchanged, took) = exchange(
            &programs,
            &[OsStr::new("./waiting")],
            &tree.root().join("tmp"),
            // Backed up and never read: cancellation, not the undelivered request, is the outcome.
            &request(MIB),
            LIMITS,
            &cancel,
        );

        assert!(seen.load(Ordering::Relaxed));
        assert_eq!(exchanged.outcome, ExchangeOutcome::Cancelled);
        assert!(took < Duration::from_secs(4), "{took:?}");
        witness.ready(2);
        witness.ended();
    }
);

case!(
    a_leader_that_exits_while_a_descendant_holds_its_pipes_succeeds_and_takes_the_group_with_it,
    held_pipes_fixture,
    {
        let (tree, programs) = setup();
        let mut witness = Witness::open(&tree, &programs);
        let ready = tree.root().join("tmp/ready");
        stand_in(
            &tree,
            "detaching",
            &format!(
                "cat > /dev/null; {HELD} while [ ! -f ready ]; do sleep 0.01; done; printf '{{}}'"
            ),
        );

        let (exchanged, took) = exchange(
            &programs,
            &[OsStr::new("./detaching")],
            &tree.root().join("tmp"),
            b"{}",
            LIMITS,
            &|| false,
        );

        assert!(ready.exists());
        assert_eq!(exchanged.outcome, ExchangeOutcome::Success, "{exchanged:?}");
        assert_eq!(exchanged.reply, b"{}");
        assert!(took < Duration::from_secs(4), "{took:?}");
        witness.ready(2);
        witness.ended();
    }
);

case!(
    stdout_past_the_cap_after_the_leader_exits_is_never_a_truncated_success,
    late_flood_fixture,
    {
        let (tree, programs) = setup();
        stand_in(
            &tree,
            "late",
            "cat > /dev/null; (sleep 0.3; head -c 2097152 /dev/zero) & printf '{}'",
        );

        let (exchanged, took) = exchange(
            &programs,
            &[OsStr::new("./late")],
            &tree.root().join("tmp"),
            b"{}",
            LIMITS,
            &|| false,
        );

        // The leader's exit settles the outcome; the late writer is killed with the group, its bytes unread.
        assert!(
            matches!(
                exchanged.outcome,
                ExchangeOutcome::Success | ExchangeOutcome::Limit
            ),
            "{exchanged:?}"
        );
        if exchanged.outcome == ExchangeOutcome::Success {
            assert_eq!(exchanged.reply, b"{}");
            assert!(exchanged.stdout_bytes <= MIB as u64);
        }
        assert!(took < Duration::from_secs(4), "{took:?}");
    }
);

case!(
    pipes_held_outside_the_group_do_not_delay_the_end,
    escaped_fixture,
    {
        let (tree, programs) = setup();
        let mut witness = Witness::open(&tree, &programs);
        assert!(!tree.root().join("tmp/ready").exists());
        let control = Release(tree.root().join("tmp/control"));
        std::fs::write(&control.0, b"held").expect("release channel");
        stand_in(
            &tree,
            "escaping",
            &format!(
                "cat > /dev/null; {ESCAPED} while [ ! -f ready ]; do sleep 0.01; done; printf '{{}}'"
            ),
        );

        let (exchanged, took) = exchange(
            &programs,
            &[OsStr::new("./escaping")],
            &tree.root().join("tmp"),
            b"{}",
            LIMITS,
            &|| false,
        );

        assert_eq!(exchanged.outcome, ExchangeOutcome::Success, "{exchanged:?}");
        assert!(took < Duration::from_secs(2), "{took:?}");
        witness.ready(2);
        // The escaped writer lives on outside the group until it is released.
        let mut byte = [0];
        assert_eq!(
            witness.0.read(&mut byte).map_err(|e| e.kind()),
            Err(io::ErrorKind::WouldBlock)
        );
        drop(control);
        witness.ended();
    }
);
