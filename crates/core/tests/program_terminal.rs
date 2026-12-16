//! The program port's terminal launch against stand-in scripts in an isolated tree: the descriptors a child is
//! given, its group and session, the claim that gates it, the end an interrupt or a stop brings, and the launch
//! errors. No test opens `/dev/tty`: the descriptors are tree files and the claim a stand-in.

#[macro_use]
#[path = "support/contained.rs"]
mod contained;
#[path = "support/programs.rs"]
mod programs;

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use winter_workspace_core::{
    ExchangeOutcome, ExchangeRefusal, Exit, ForegroundClaim, Interrupts, OsPrograms, RunPrograms,
    TerminalLaunch, TerminalLoan,
};
use winter_workspace_test_support::TempTree;

const GRACE: Duration = Duration::from_millis(500);

fn setup() -> (TempTree, OsPrograms, PathBuf) {
    let tree = TempTree::new().expect("tree");
    let programs = programs::pinned(&tree);
    let cwd = tree.root().join("tmp");
    (tree, programs, cwd)
}

/// Writes the stand-in `name` under the tree's `tmp/`.
fn stand_in(tree: &TempTree, name: &str, body: &str) {
    let path = tree.root().join("tmp").join(name);
    tree.executable(&path, &format!("#!/bin/sh\n{body}\n"))
        .expect("stand-in");
}

fn claims_nothing() -> io::Result<()> {
    Ok(())
}

/// Fails the spawn unless the child already leads its own group, which is what the plugin's group must be before
/// the binary's claim makes it the foreground.
fn claims_as_leader() -> io::Result<()> {
    if rustix::process::getpgrp() == rustix::process::getpid() {
        Ok(())
    } else {
        Err(io::Error::other(
            "the claim ran before the child led its group",
        ))
    }
}

fn fails() -> io::Result<()> {
    // EPERM
    Err(io::Error::from_raw_os_error(1))
}

/// Leaves a mark in the working directory, so a script can tell that the claim ran before it did.
fn marks() -> io::Result<()> {
    rustix::fs::open(
        "claimed",
        rustix::fs::OFlags::CREATE | rustix::fs::OFlags::WRONLY,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
    )
    .map(drop)
    .map_err(|errno| io::Error::from_raw_os_error(errno.raw_os_error()))
}

/// Lists the stand-in shell's descriptors into `listing`. A child shell does the listing and its redirection, since
/// a shell may park the stream it redirects on a further descriptor of its own.
const LIST_DESCRIPTORS: &str = "/bin/sh -c 'ls -l /proc/$1/fd > listing' list $$; :";

/// The descriptors the stand-in listed in `listing`, less the one its shell reads the script through: which number
/// that takes is the shell's choice, so it is known by what it links to.
fn childs_descriptors(cwd: &Path) -> Vec<u32> {
    let listing = std::fs::read_to_string(cwd.join("listing")).expect("listing");
    let mut descriptors: Vec<u32> = listing
        .lines()
        .filter_map(|line| line.split_once(" -> "))
        .filter(|(_, target)| !target.ends_with("/tmp/plugin"))
        .map(|(entry, _)| {
            let number = entry.split_whitespace().next_back().expect("descriptor");
            number.parse().expect("descriptor number")
        })
        .collect();
    descriptors.sort_unstable();
    descriptors
}

/// The files a launch is given: what the child reads on stdin, and where its stdout and stderr go.
struct Stdio {
    cwd: PathBuf,
}

impl Stdio {
    fn loan(&self, stdin: &[u8], request: &[u8], claim: ForegroundClaim) -> TerminalLoan {
        std::fs::write(self.cwd.join("stdin"), stdin).expect("stdin");
        std::fs::write(self.cwd.join("request"), request).expect("request");
        let open = |name: &str| -> OwnedFd {
            File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(self.cwd.join(name))
                .expect(name)
                .into()
        };
        TerminalLoan::new(
            open("stdin"),
            open("stdout"),
            open("stderr"),
            File::open(self.cwd.join("request"))
                .expect("request")
                .into(),
            claim,
        )
    }
}

fn launch(
    programs: &OsPrograms,
    cwd: &Path,
    args: &[&OsStr],
    loan: &TerminalLoan,
    interrupts: &Interrupts,
) -> (ExchangeOutcome, Duration) {
    let started = Instant::now();
    let outcome = programs.terminal(&TerminalLaunch {
        args,
        cwd,
        env: &[],
        remove: &[],
        loan,
        interrupts,
        grace: GRACE,
    });
    (outcome, started.elapsed())
}

fn run(
    tree: &TempTree,
    programs: &OsPrograms,
    cwd: &Path,
    script: &str,
    claim: ForegroundClaim,
) -> ExchangeOutcome {
    stand_in(tree, "plugin", script);
    let loan = Stdio { cwd: cwd.into() }.loan(b"typed\n", b"{\"kind\":\"action\"}\n", claim);
    launch(
        programs,
        cwd,
        &[OsStr::new("./plugin")],
        &loan,
        &Interrupts::new(),
    )
    .0
}

#[test]
fn a_port_without_terminal_launch_refuses_as_unsupported() {
    struct Bare;
    impl RunPrograms for Bare {
        fn run(
            &self,
            _: &winter_workspace_core::Call<'_>,
        ) -> io::Result<winter_workspace_core::Finished> {
            unreachable!("a terminal launch runs nothing else")
        }
    }
    let (tree, _, cwd) = setup();
    let loan = Stdio { cwd: cwd.clone() }.loan(b"", b"", claims_nothing);
    let outcome = Bare.terminal(&TerminalLaunch {
        args: &[OsStr::new("./plugin")],
        cwd: &cwd,
        env: &[],
        remove: &[],
        loan: &loan,
        interrupts: &Interrupts::new(),
        grace: GRACE,
    });
    assert_eq!(
        outcome,
        ExchangeOutcome::Refused(ExchangeRefusal::Unsupported)
    );
    drop(tree);
}

case!(
    descriptors_zero_to_three_are_the_prepared_ones_and_three_reads_the_whole_request,
    descriptors_fixture,
    {
        let (tree, programs, cwd) = setup();
        let outcome = run(
            &tree,
            &programs,
            &cwd,
            &format!(
                "read line; echo \"got $line\"; echo to-stderr >&2; cat <&3 > request-copy; {LIST_DESCRIPTORS}"
            ),
            claims_nothing,
        );

        assert_eq!(outcome, ExchangeOutcome::Success);
        let read = |name: &str| std::fs::read_to_string(cwd.join(name)).expect(name);
        assert_eq!(read("stdout"), "got typed\n");
        assert_eq!(read("stderr"), "to-stderr\n");
        assert_eq!(read("request-copy"), "{\"kind\":\"action\"}\n");
        assert_eq!(childs_descriptors(&cwd), [0, 1, 2, 3]);
    }
);

case!(
    a_descriptor_the_caller_holds_open_above_three_is_not_the_childs,
    inherited_fixture,
    {
        let (tree, programs, cwd) = setup();
        // A descriptor above 3 that stays open across exec, as any opened without close-on-exec does.
        let held = rustix::io::fcntl_dupfd_cloexec(std::io::stdout(), 10).expect("duplicate");
        rustix::io::fcntl_setfd(&held, rustix::io::FdFlags::empty()).expect("clear close-on-exec");
        assert!(held.as_raw_fd() > 3, "the held descriptor sits above 3");
        let outcome = run(&tree, &programs, &cwd, LIST_DESCRIPTORS, claims_nothing);

        assert_eq!(outcome, ExchangeOutcome::Success);
        assert_eq!(childs_descriptors(&cwd), [0, 1, 2, 3]);
        drop(held);
    }
);

case!(
    the_child_leads_a_new_group_in_the_callers_session,
    group_fixture,
    {
        let (tree, programs, cwd) = setup();
        // The claim itself checks that the group is led before it runs: a spawn that succeeds shows it.
        let outcome = run(
            &tree,
            &programs,
            &cwd,
            "read -r pid _ _ _ pgrp session _ < /proc/$$/stat; echo \"$pid $pgrp $session\" > ids",
            claims_as_leader,
        );

        assert_eq!(outcome, ExchangeOutcome::Success);
        let ids = std::fs::read_to_string(cwd.join("ids")).expect("ids");
        let words: Vec<&str> = ids.split_whitespace().collect();
        assert_eq!(words[0], words[1], "the child leads its own group");
        let own = |id: rustix::process::Pid| id.as_raw_nonzero().to_string();
        assert_ne!(words[1], own(rustix::process::getpgrp()));
        assert_eq!(
            words[2],
            own(rustix::process::getsid(None).expect("own session"))
        );
    }
);

case!(
    the_claim_runs_before_the_program_does,
    claim_order_fixture,
    {
        let (tree, programs, cwd) = setup();
        let outcome = run(
            &tree,
            &programs,
            &cwd,
            "if [ -f claimed ]; then echo claimed-first > order; else echo too-late > order; fi",
            marks,
        );

        assert_eq!(outcome, ExchangeOutcome::Success);
        assert_eq!(
            std::fs::read_to_string(cwd.join("order")).expect("order"),
            "claimed-first\n"
        );
    }
);

case!(
    a_failing_claim_starts_no_plugin_and_is_a_launch_error,
    failing_claim_fixture,
    {
        let (tree, programs, cwd) = setup();
        let outcome = run(&tree, &programs, &cwd, ": > started", fails);

        assert_eq!(
            outcome,
            ExchangeOutcome::LaunchError(io::ErrorKind::PermissionDenied)
        );
        assert!(!cwd.join("started").exists());
    }
);

case!(
    an_interrupt_pending_before_the_launch_starts_nothing,
    pending_fixture,
    {
        let (tree, programs, cwd) = setup();
        stand_in(&tree, "plugin", ": > started");
        let loan = Stdio { cwd: cwd.clone() }.loan(b"", b"", claims_nothing);
        let interrupts = Interrupts::new();
        interrupts.note();

        let (outcome, _) = launch(
            &programs,
            &cwd,
            &[OsStr::new("./plugin")],
            &loan,
            &interrupts,
        );

        assert_eq!(outcome, ExchangeOutcome::Cancelled);
        assert!(!cwd.join("started").exists());
    }
);

case!(exit_codes_and_signals_are_the_outcome, exit_fixture, {
    let (tree, programs, cwd) = setup();
    assert_eq!(
        run(&tree, &programs, &cwd, "exit 3", claims_nothing),
        ExchangeOutcome::Exit(Exit::Code(3))
    );
    assert_eq!(
        run(&tree, &programs, &cwd, "kill -KILL $$", claims_nothing),
        ExchangeOutcome::Exit(Exit::Signal(9))
    );
});

case!(
    a_missing_program_and_an_unusable_command_start_nothing,
    missing_fixture,
    {
        let (tree, programs, cwd) = setup();
        let loan = Stdio { cwd: cwd.clone() }.loan(b"", b"", claims_nothing);
        let interrupts = Interrupts::new();

        let (missing, _) = launch(
            &programs,
            &cwd,
            &[OsStr::new("./absent")],
            &loan,
            &interrupts,
        );
        let (empty, _) = launch(&programs, &cwd, &[], &loan, &interrupts);

        assert_eq!(
            missing,
            ExchangeOutcome::LaunchError(io::ErrorKind::NotFound)
        );
        assert_eq!(empty, ExchangeOutcome::Refused(ExchangeRefusal::Command));
        drop(tree);
    }
);

/// A FIFO only the fixture's writers hold: after readiness, EOF shows that every one of them is gone.
struct Witness(File);

impl Witness {
    fn open(cwd: &Path) -> Self {
        let path = cwd.join("witness");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &path,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .expect("fifo");
        let anchor = File::options()
            .read(true)
            .write(true)
            .open(&path)
            .expect("anchor");
        let reader = File::open(&path).expect("reader");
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

// A leader and one descendant that ignores SIGTERM, each holding the witness; `ready` appears once both have
// announced themselves.
const STUBBORN: &str = "exec 3<>witness; printf r >&3; \
    sh -c 'trap \"\" TERM; printf r >&3; : > ready; while :; do sleep 0.01; done' &";

case!(
    an_interrupt_during_the_wait_ends_the_group_after_the_grace_and_reaps_it,
    interrupt_fixture,
    {
        let (tree, programs, cwd) = setup();
        let mut witness = Witness::open(&cwd);
        // The leader ignores SIGTERM too, so only the kill after the grace ends it.
        stand_in(
            &tree,
            "plugin",
            &format!("trap '' TERM; {STUBBORN} while :; do sleep 0.01; done"),
        );
        let loan = Stdio { cwd: cwd.clone() }.loan(b"", b"", claims_nothing);
        let interrupts = Interrupts::new();

        let (outcome, took) = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !cwd.join("ready").exists() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                interrupts.note();
            });
            launch(
                &programs,
                &cwd,
                &[OsStr::new("./plugin")],
                &loan,
                &interrupts,
            )
        });

        assert_eq!(outcome, ExchangeOutcome::Cancelled);
        // The whole grace the SIGTERM-proof group takes, then the kill.
        assert!(took >= Duration::from_millis(400), "{took:?}");
        assert!(took < Duration::from_secs(4), "{took:?}");
        witness.ready(2);
        witness.ended();
    }
);

case!(
    a_self_stopped_child_is_terminated_with_its_group_and_reaped,
    stopped_fixture,
    {
        let (tree, programs, cwd) = setup();
        let mut witness = Witness::open(&cwd);
        stand_in(
            &tree,
            "plugin",
            &format!("{STUBBORN} while [ ! -f ready ]; do sleep 0.01; done; kill -STOP $$"),
        );
        let loan = Stdio { cwd: cwd.clone() }.loan(b"", b"", claims_nothing);

        let (outcome, took) = launch(
            &programs,
            &cwd,
            &[OsStr::new("./plugin")],
            &loan,
            &Interrupts::new(),
        );

        assert_eq!(outcome, ExchangeOutcome::Exit(Exit::Signal(19)));
        assert!(took < Duration::from_secs(4), "{took:?}");
        witness.ready(2);
        witness.ended();
    }
);

case!(
    descendants_left_in_the_group_when_the_leader_exits_are_killed_with_it,
    leftover_fixture,
    {
        let (tree, programs, cwd) = setup();
        let mut witness = Witness::open(&cwd);
        stand_in(
            &tree,
            "plugin",
            &format!("{STUBBORN} while [ ! -f ready ]; do sleep 0.01; done"),
        );
        let loan = Stdio { cwd: cwd.clone() }.loan(b"", b"", claims_nothing);

        let (outcome, took) = launch(
            &programs,
            &cwd,
            &[OsStr::new("./plugin")],
            &loan,
            &Interrupts::new(),
        );

        assert_eq!(outcome, ExchangeOutcome::Success);
        assert!(took < Duration::from_secs(2), "{took:?}");
        witness.ready(2);
        witness.ended();
    }
);
