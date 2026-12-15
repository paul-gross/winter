//! The program port's lookup, wait, deadline, groups, and interrupt, against stub programs in an isolated tree.

use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::{Pid, WaitOptions, getpgrp, waitpid};
use winter_workspace_core::{
    Call, Ended, Exit, Finished, Interrupts, OsPrograms, ProcessEnv, ProcessGroup, Program,
    RunPrograms, Stdin, StreamError,
};
use winter_workspace_test_support::TempTree;

fn shell<'a>(tree: &'a TempTree, args: &'a [&'a OsStr]) -> Call<'a> {
    Call {
        program: Program::Shell,
        args,
        cwd: tree.root(),
        timeout: Some(Duration::from_secs(5)),
        stdin: Stdin::Null,
        remove: &[],
        env: &[],
        group: ProcessGroup::Inherit,
        interrupts: None,
    }
}

#[test]
fn shell_lines_are_live_ordered_bytes_with_a_final_unterminated_line() {
    let (tree, programs) = with_stub_git("exit 99");
    let args = [OsStr::new(
        "printf 'first\\n'; while [ ! -f acknowledged ]; do sleep 0.01; done; \
         printf '\\377\\n' >&2; printf '\\nlast'; exit 3",
    )];
    let mut lines = Vec::new();
    let exit = programs
        .stream(&shell(&tree, &args), &mut |line| {
            if line == b"first" {
                std::fs::write(tree.root().join("acknowledged"), b"yes")
                    .expect("acknowledge live output");
            }
            lines.push(line.to_vec());
        })
        .expect("stream");
    assert_eq!(exit, Exit::Code(3));
    assert_eq!(
        lines,
        [b"first".to_vec(), vec![255], vec![], b"last".to_vec()]
    );
}

#[test]
fn streaming_reports_a_self_signal_and_deadlines_even_after_eof() {
    let (tree, programs) = with_stub_git("exit 99");
    for (script, expected) in [
        ("kill -TERM $$", Exit::Signal(15)),
        ("sleep 60 & wait", Exit::Signal(9)),
        ("exec >&- 2>&-; sleep 60", Exit::Signal(9)),
    ] {
        let args = [OsStr::new(script)];
        let mut call = shell(&tree, &args);
        call.timeout = Some(Duration::from_millis(300));
        let started = Instant::now();
        assert_eq!(
            programs.stream(&call, &mut |_| {}).expect("stream"),
            expected
        );
        assert!(started.elapsed() < Duration::from_secs(3), "{script}");
    }
}

#[test]
fn streaming_timeout_terminates_a_direct_child() {
    let tree = TempTree::new().expect("tree");
    let mut invocation = tree.invocation(&std::env::current_exe().expect("test executable"));
    invocation.args = ["--ignored", "--exact", "streaming_timeout_fixture"]
        .map(Into::into)
        .to_vec();
    invocation
        .env
        .set("WINTER_TEST_FIXTURE", "streaming_timeout_fixture");
    invocation.env.set(
        "WINTER_TEST_TMPDIR",
        tree.root().join("tmp").to_str().expect("tree path"),
    );
    let observed = winter_workspace_test_support::invoke(invocation).expect("fixture");
    assert_eq!(
        observed.exit,
        winter_workspace_test_support::Exit::Code(0),
        "{observed:?}"
    );
}

#[test]
#[ignore]
fn streaming_timeout_fixture() {
    if std::env::var("WINTER_TEST_FIXTURE").as_deref() != Ok("streaming_timeout_fixture") {
        return;
    }
    let (tree, programs) = with_stub_git("exit 99");
    let setup = [OsStr::new("mkfifo witness hold")];
    assert_eq!(
        programs.run(&shell(&tree, &setup)).expect("fifos").exit,
        Exit::Code(0)
    );
    let witness = tree.root().join("witness");
    let (sent, received) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut witness = std::fs::File::open(witness).expect("open witness");
        let mut byte = [0];
        sent.send(witness.read(&mut byte)).expect("readiness");
        sent.send(witness.read(&mut byte)).expect("end of witness");
    });
    // Only the direct child owns the writer. Its read has no producer and cannot
    // finish naturally; the adapter must terminate it to close the witness.
    let args = [OsStr::new(
        "/bin/sh -c 'exec 3>witness; exec 4<>hold; printf r >&3; printf \"ready\\n\"; \
         read -r held <&4' & wait",
    )];
    let call = shell(&tree, &args);
    let mut ready = false;
    assert_eq!(
        programs
            .stream(&call, &mut |line| {
                assert_eq!(line, b"ready");
                assert_eq!(
                    received
                        .recv_timeout(Duration::from_secs(2))
                        .expect("direct child announced readiness")
                        .expect("read readiness"),
                    1,
                    "witness must be ready before judging EOF"
                );
                ready = true;
            })
            .expect("stream"),
        Exit::Signal(9)
    );
    assert!(ready, "direct child must announce readiness before timeout");
    assert_eq!(
        received
            .recv_timeout(Duration::from_secs(2))
            .expect("streaming timeout must close the direct child's lifetime witness")
            .expect("read witness EOF"),
        0,
        "direct child's witness must reach EOF"
    );
    reader.join().expect("witness reader");
}

#[test]
fn shell_environment_removals_precede_overlays_and_do_not_change_the_snapshot() {
    let tree = TempTree::new().expect("tree");
    let mut env = tree.env().clone();
    env.set("LANGUAGE", "custom");
    env.set("LC_ALL", "C.UTF-8");
    env.set("WINTER_LAUNCH_TIME", "123");
    env.set("TO_REMOVE", "original");
    let programs = OsPrograms::new(
        &ProcessEnv::from_vars(env.variables().map(|(k, v)| (k.to_owned(), v.to_owned()))),
        false,
    );
    let args = [OsStr::new(
        "printf '%s|%s|%s|%s|%s' \"$LANGUAGE\" \"$LC_ALL\" \
         \"${WINTER_LAUNCH_TIME-absent}\" \"${TO_REMOVE-absent}\" \"$GIT_SSH_COMMAND\"",
    )];
    let remove = [OsStr::new("TO_REMOVE")];
    let overlay = [(OsStr::new("TO_REMOVE"), OsStr::new("overlay"))];
    let mut call = shell(&tree, &args);
    call.remove = &remove;
    let removed = programs.run(&call).expect("run");
    assert_eq!(removed.stdout, b"custom|C.UTF-8|absent|absent|ssh -o ConnectTimeout=10 -o ServerAliveInterval=30 -o ServerAliveCountMax=3");
    call.env = &overlay;
    assert!(
        programs
            .run(&call)
            .expect("run")
            .stdout
            .windows(9)
            .any(|s| s == b"|overlay|")
    );
    call.env = &[];
    call.remove = &[];
    assert!(
        programs
            .run(&call)
            .expect("run")
            .stdout
            .windows(10)
            .any(|s| s == b"|original|")
    );
}

#[test]
fn denied_stdin_inheritance_reads_eof() {
    let (tree, programs) = with_stub_git("exit 99");
    let args = [OsStr::new("cat; printf eof")];
    let mut call = shell(&tree, &args);
    call.stdin = Stdin::Inherit;
    assert_eq!(programs.run(&call).expect("run").stdout, b"eof");
    let mut lines = Vec::new();
    assert_eq!(
        programs
            .stream(&call, &mut |line| lines.push(line.to_vec()))
            .expect("stream"),
        Exit::Code(0)
    );
    assert_eq!(lines, [b"eof"]);
}

#[test]
fn authorized_stdin_inheritance_receives_only_the_fixture_input() {
    let tree = TempTree::new().expect("tree");
    let mut invocation = tree.invocation(&std::env::current_exe().expect("test executable"));
    invocation.args = ["--ignored", "--exact", "stdin_fixture"]
        .map(Into::into)
        .to_vec();
    invocation.env.set("WINTER_TEST_FIXTURE", "stdin_fixture");
    invocation.env.set(
        "WINTER_TEST_TMPDIR",
        tree.root().join("tmp").to_str().expect("tree path"),
    );
    invocation.stdin = b"supplied input\n".to_vec();
    let observed = winter_workspace_test_support::invoke(invocation).expect("fixture");
    assert_eq!(
        observed.exit,
        winter_workspace_test_support::Exit::Code(0),
        "{observed:?}"
    );
}

#[test]
#[ignore]
fn stdin_fixture() {
    if std::env::var("WINTER_TEST_FIXTURE").as_deref() != Ok("stdin_fixture") {
        return;
    }
    let tree = TempTree::new().expect("tree");
    let programs = OsPrograms::new(
        &ProcessEnv::from_vars(
            tree.env()
                .variables()
                .map(|(k, v)| (k.to_owned(), v.to_owned())),
        ),
        true,
    );
    let args = [OsStr::new("cat")];
    let mut call = shell(&tree, &args);
    assert_eq!(programs.run(&call).expect("null input").stdout, b"");
    call.stdin = Stdin::Inherit;
    let denied = OsPrograms::new(
        &ProcessEnv::from_vars(
            tree.env()
                .variables()
                .map(|(k, v)| (k.to_owned(), v.to_owned())),
        ),
        false,
    );
    assert_eq!(denied.run(&call).expect("denied input").stdout, b"");
    let mut lines = Vec::new();
    assert_eq!(
        programs
            .stream(&call, &mut |line| lines.push(line.to_vec()))
            .expect("stream"),
        Exit::Code(0)
    );
    assert_eq!(lines, [b"supplied input"]);
}

#[test]
fn a_stream_deadline_delivers_the_partial_line_already_read() {
    let (tree, programs) = with_stub_git("exit 99");
    let args = [OsStr::new("printf ready; sleep 60")];
    let mut call = shell(&tree, &args);
    call.timeout = Some(Duration::from_millis(300));
    let mut lines = Vec::new();
    assert_eq!(
        programs
            .stream(&call, &mut |line| lines.push(line.to_vec()))
            .expect("stream"),
        Exit::Signal(9)
    );
    assert_eq!(lines, [b"ready"]);
}

#[test]
fn git_keeps_its_c_locale() {
    let (tree, _) = with_stub_git("printf '%s|%s' \"$LANGUAGE\" \"$LC_ALL\"");
    let mut env = tree.env().clone();
    env.set("LANGUAGE", "custom");
    env.set("LC_ALL", "C.UTF-8");
    let programs = OsPrograms::new(
        &ProcessEnv::from_vars(env.variables().map(|(k, v)| (k.to_owned(), v.to_owned()))),
        false,
    );
    assert_eq!(run(&tree, &programs, &[], None).stdout, b"C|C");
}

/// An isolated tree whose `bin/git` is the shell script `body`, and the programs of its pinned environment.
fn with_stub_git(body: &str) -> (TempTree, OsPrograms) {
    let tree = TempTree::new().expect("an isolated tree");
    let bin = tree.root().join("bin");
    std::fs::create_dir_all(&bin).expect("a bin directory");
    let git = bin.join("git");
    tree.executable(&git, &format!("#!/bin/sh\n{body}\n"))
        .expect("a stub");
    let programs = OsPrograms::new(
        &ProcessEnv::from_vars(
            tree.env()
                .variables()
                .map(|(name, value)| (name.to_owned(), value.to_owned())),
        ),
        false,
    );
    (tree, programs)
}

fn run(
    tree: &TempTree,
    programs: &OsPrograms,
    args: &[&str],
    timeout: Option<Duration>,
) -> Finished {
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    programs
        .run(&Call {
            program: Program::Git,
            stdin: Stdin::Null,
            remove: &[],
            args: &args,
            cwd: tree.root(),
            timeout,
            env: &[],
            group: ProcessGroup::Inherit,
            interrupts: None,
        })
        .expect("a finished call")
}

#[test]
fn workspace_is_the_file_in_the_path_the_call_gives_its_child() {
    let tree = TempTree::new().expect("an isolated tree");
    let stub = |directory: &str| {
        let bin = tree.root().join(directory);
        std::fs::create_dir_all(&bin).expect("a bin directory");
        let workspace = bin.join("winter-workspace");
        tree.executable(
            &workspace,
            &format!("#!/bin/sh\nprintf '%s' '{directory}'\n"),
        )
        .expect("a stub");
        bin.into_os_string()
    };
    // `bin/` of a tree is first on its pinned `PATH`.
    stub("bin");
    let other = stub("other");
    let programs = OsPrograms::new(
        &ProcessEnv::from_vars(
            tree.env()
                .variables()
                .map(|(name, value)| (name.to_owned(), value.to_owned())),
        ),
        false,
    );
    let run = |env: &[(&OsStr, &OsStr)]| {
        programs
            .run(&Call {
                program: Program::Workspace,
                args: &[],
                cwd: tree.root(),
                timeout: Some(Duration::from_secs(5)),
                env,
                remove: &[],
                stdin: Stdin::Null,
                group: ProcessGroup::Inherit,
                interrupts: None,
            })
            .expect("a finished call")
            .stdout
    };

    assert_eq!(run(&[]), b"bin");
    assert_eq!(run(&[(OsStr::new("PATH"), other.as_os_str())]), b"other");
}

#[test]
fn a_megabyte_on_stderr_within_the_timeout_is_captured_whole() {
    let (tree, programs) =
        with_stub_git("head -c 1048576 /dev/zero | tr '\\0' x >&2\nprintf out\nexit 0");

    let finished = run(&tree, &programs, &["fetch"], Some(Duration::from_secs(30)));

    assert_eq!(finished.exit, Exit::Code(0));
    assert_eq!(finished.stdout, b"out");
    assert_eq!(finished.stderr.len(), 1_048_576);
}

#[test]
fn a_call_without_a_timeout_waits_for_the_program() {
    let (tree, programs) = with_stub_git("sleep 0.3\necho done\nexit 3");

    let finished = run(&tree, &programs, &["status"], None);

    assert_eq!(finished.exit, Exit::Code(3));
    assert_eq!(finished.stdout, b"done\n");
}

#[test]
fn a_program_past_its_deadline_is_killed_with_the_child_that_holds_its_stderr() {
    let (tree, programs) = with_stub_git("sleep 60 &\nsleep 60");
    let started = Instant::now();

    let finished = run(
        &tree,
        &programs,
        &["fetch", "origin"],
        Some(Duration::from_millis(1500)),
    );

    assert!(
        started.elapsed() < Duration::from_millis(2500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(finished.exit, Exit::Signal(9));
    assert_eq!(
        String::from_utf8_lossy(&finished.stderr),
        "Timeout: the command \"git fetch origin\" did not complete in 1 secs."
    );
}

#[test]
fn a_program_that_closes_its_streams_and_runs_on_is_killed_at_the_deadline() {
    let (tree, programs) = with_stub_git("exec >&- 2>&-\nsleep 60");
    let started = Instant::now();

    let finished = run(
        &tree,
        &programs,
        &["fetch"],
        Some(Duration::from_millis(500)),
    );

    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(finished.exit, Exit::Signal(9));
}

#[test]
fn a_variable_of_a_call_is_laid_over_that_call_alone() {
    let (tree, programs) = with_stub_git("printf '%s' \"$WINTER_X\"");
    let args = [OsStr::new("status")];
    let call = |env: &'static [(&'static OsStr, &'static OsStr)]| Call {
        program: Program::Git,
        stdin: Stdin::Null,
        remove: &[],
        args: &args,
        cwd: tree.root(),
        timeout: None,
        env,
        group: ProcessGroup::Inherit,
        interrupts: None,
    };

    let given: [(&OsStr, &OsStr); 1] = [(OsStr::new("WINTER_X"), OsStr::new("1"))];
    let laid = programs
        .run(&Call {
            program: Program::Git,
            stdin: Stdin::Null,
            remove: &[],
            args: &args,
            cwd: tree.root(),
            timeout: None,
            env: &given,
            group: ProcessGroup::Inherit,
            interrupts: None,
        })
        .expect("a finished call");
    let after = programs.run(&call(&[])).expect("a finished call");

    assert_eq!(laid.stdout, b"1");
    assert_eq!(after.stdout, b"");
}

#[test]
fn a_variable_of_a_call_wins_over_the_snapshot_one_of_its_name() {
    let (tree, programs) = with_stub_git("printf '%s' \"$LC_ALL\"");
    let args = [OsStr::new("status")];

    let finished = programs
        .run(&Call {
            program: Program::Git,
            stdin: Stdin::Null,
            remove: &[],
            args: &args,
            cwd: tree.root(),
            timeout: None,
            env: &[(OsStr::new("LC_ALL"), OsStr::new("given"))],
            group: ProcessGroup::Inherit,
            interrupts: None,
        })
        .expect("a finished call");

    assert_eq!(finished.stdout, b"given");
}

/// The programs of the pinned environment of a tree that holds nothing else.
fn pinned() -> (TempTree, OsPrograms) {
    with_stub_git("exit 99")
}

/// A stand-in at `path` below the tree's root that writes each of its arguments in brackets.
fn echoing_stub(tree: &TempTree, path: &str) {
    let path = tree.root().join(path);
    std::fs::create_dir_all(path.parent().expect("a directory")).expect("the directory");
    tree.executable(&path, "#!/bin/sh\nprintf '[%s]' \"$@\"\n")
        .expect("a stub");
}

fn argv<'a>(tree: &'a TempTree, args: &'a [&'a OsStr]) -> Call<'a> {
    Call {
        program: Program::Argv,
        ..shell(tree, args)
    }
}

#[test]
fn argv_runs_a_program_of_the_childs_path_with_its_arguments_as_given() {
    let (tree, programs) = pinned();
    echoing_stub(&tree, "tools/stand-in");
    let path = tree.root().join("tools").into_os_string();
    let env = [(OsStr::new("PATH"), path.as_os_str())];
    let args = ["stand-in", "a b", "", "$HOME;*"].map(OsStr::new);
    let mut call = argv(&tree, &args);
    call.env = &env;

    let finished = programs.run(&call).expect("run");

    assert_eq!(finished.exit, Exit::Code(0));
    assert_eq!(finished.stdout, b"[a b][][$HOME;*]");
}

#[test]
fn argv_gives_the_child_the_word_as_its_own_name() {
    let (tree, programs) = pinned();
    let args = ["sh", "-c", "printf %s \"$0\""].map(OsStr::new);

    let finished = programs.run(&argv(&tree, &args)).expect("run");

    assert_eq!(finished.stdout, b"sh");
}

#[test]
fn argv_reads_a_word_that_holds_a_slash_from_the_directory_of_the_call() {
    let (tree, programs) = pinned();
    echoing_stub(&tree, "below/bin/x");
    let cwd = tree.root().join("below");
    let args = ["./bin/x", "one"].map(OsStr::new);
    let mut call = argv(&tree, &args);
    call.cwd = &cwd;

    assert_eq!(programs.run(&call).expect("run").stdout, b"[one]");
}

#[test]
fn an_absent_argv_program_fails_to_start_with_the_message_of_the_system_alone() {
    let (tree, programs) = pinned();
    for word in ["no-such-program", "./no-such-program"] {
        let args = [OsStr::new(word)];

        let error = programs.run(&argv(&tree, &args)).expect_err("no program");

        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{word}");
        assert!(!error.to_string().contains("no-such"), "{error}");
    }
}

#[test]
fn argv_without_arguments_names_no_program() {
    let (tree, programs) = pinned();

    let error = programs.run(&argv(&tree, &[])).expect_err("refused");

    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn the_timeout_line_of_argv_names_its_program_once() {
    let (tree, programs) = pinned();
    let args = ["sleep", "60"].map(OsStr::new);
    let mut call = argv(&tree, &args);
    call.timeout = Some(Duration::from_secs(1));

    let finished = programs.run(&call).expect("run");

    assert_eq!(finished.exit, Exit::Signal(9));
    assert_eq!(
        String::from_utf8_lossy(&finished.stderr),
        "Timeout: the command \"sleep 60\" did not complete in 1 secs."
    );
}

/// Looks at `held` until it is true, within a bounded time.
#[track_caller]
fn eventually(subject: &str, held: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !held() {
        assert!(Instant::now() < deadline, "{subject}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Only fixture writers hold this FIFO. Readiness must be consumed before EOF
/// says anything about their lifetime; no process-table scan is needed.
struct Lifetime(std::fs::File);

impl Lifetime {
    fn ready(&mut self) {
        let mut remaining = 2;
        let deadline = Instant::now() + Duration::from_secs(5);
        while remaining != 0 {
            let mut byte = [0];
            match self.0.read(&mut byte) {
                Ok(1) => {
                    assert_eq!(byte, [b'r']);
                    remaining -= 1;
                }
                Ok(0) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                other => panic!("read lifetime readiness: {other:?}"),
            }
            assert!(Instant::now() < deadline, "both fixture writers ready");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn held(&mut self) {
        let error = self
            .0
            .read(&mut [0])
            .expect_err("a fixture writer survives");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    }

    fn ended(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.0.read(&mut [0]) {
                Ok(0) => return,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                other => panic!("read lifetime EOF: {other:?}"),
            }
            assert!(
                Instant::now() < deadline,
                "fixture writers must close witness"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Removal is a durable release: a child starting after its owner unwinds also
/// sees it. Unlike a FIFO open, checking this channel cannot block at startup.
struct Release(std::path::PathBuf);

impl Drop for Release {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn lifetime(tree: &TempTree, programs: &OsPrograms) -> (Lifetime, Release) {
    let args = [OsStr::new("mkfifo witness")];
    assert_eq!(
        programs.run(&shell(tree, &args)).expect("fifos").exit,
        Exit::Code(0)
    );
    let anchor = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(tree.root().join("witness"))
        .expect("witness anchor");
    let reader = std::fs::File::open(tree.root().join("witness")).expect("witness reader");
    rustix::io::ioctl_fionbio(&reader, true).expect("nonblocking witness");
    drop(anchor);
    let control = tree.root().join("control");
    std::fs::write(&control, b"held").expect("owned release channel");
    (Lifetime(reader), Release(control))
}

// Both shells and every polling sleep inherit fd 3. EOF claims only these
// writers, not arbitrary group members. Read/write open cannot block if the
// reader has already unwound. The child waits for release, never a fixed stall.
const HELD_CHILD: &str = "exec 3<>witness; printf r >&3; \
    sh -c 'printf r >&3; : > ready; while [ -f control ]; do sleep 0.01; done' & wait";
const ESCAPED_CHILD: &str = "exec 3<>witness; printf r >&3; \
    setsid sh -c 'printf r >&3; : > ready; while [ -f control ]; do sleep 0.01; done' & wait";

/// The numbers a child wrote.
fn numbers(written: &[u8]) -> Vec<i32> {
    String::from_utf8_lossy(written)
        .split_whitespace()
        .map(|word| word.parse().expect("a number"))
        .collect()
}

/// Runs `script` in `group` under a timeout of one second, which it outlives, and answers what it wrote with
/// the time the call took.
fn expired(
    tree: &TempTree,
    programs: &OsPrograms,
    group: ProcessGroup,
    script: &str,
) -> (Finished, Duration) {
    let args = [OsStr::new(script)];
    let mut call = shell(tree, &args);
    call.group = group;
    call.timeout = Some(Duration::from_secs(1));
    let started = Instant::now();
    let finished = programs.run(&call).expect("run");
    let took = started.elapsed();
    assert_eq!(finished.exit, Exit::Signal(9));
    assert!(
        String::from_utf8_lossy(&finished.stderr).starts_with("Timeout: "),
        "{finished:?}"
    );
    (finished, took)
}

/// A script that writes the id of its shell and the process group of it.
const OWN_IDS: &str = "read -r _ _ _ _ group _ < /proc/$$/stat; echo \"$$ $group\"";

#[test]
fn a_child_of_its_own_group_leads_it() {
    let (tree, programs) = pinned();
    let args = [OsStr::new(OWN_IDS)];
    let mut call = shell(&tree, &args);
    call.group = ProcessGroup::Own;

    let ids = numbers(&programs.run(&call).expect("run").stdout);

    assert_eq!(ids[0], ids[1]);
    assert_ne!(ids[1], getpgrp().as_raw_nonzero().get());
}

#[test]
fn a_child_of_a_shared_group_is_in_that_of_this_process() {
    let (tree, programs) = pinned();
    let args = [OsStr::new(OWN_IDS)];
    let mut call = shell(&tree, &args);
    call.group = ProcessGroup::Shared;

    let ids = numbers(&programs.run(&call).expect("run").stdout);

    assert_eq!(ids[1], getpgrp().as_raw_nonzero().get());
}

#[test]
fn the_timeout_of_a_child_of_its_own_group_kills_all_fixture_writers() {
    let (tree, programs) = pinned();
    let (mut witness, _control) = lifetime(&tree, &programs);
    expired(&tree, &programs, ProcessGroup::Own, HELD_CHILD);
    witness.ready();
    witness.ended();
}

#[test]
fn a_descendant_that_left_the_group_with_the_pipes_does_not_delay_the_timeout() {
    let (tree, programs) = pinned();
    let (mut witness, control) = lifetime(&tree, &programs);
    let (_, took) = expired(&tree, &programs, ProcessGroup::Own, ESCAPED_CHILD);
    witness.ready();
    witness.held();
    assert!(took < Duration::from_secs(3), "{took:?}");
    drop(control);
    witness.ended();
}

#[test]
fn the_timeout_of_a_child_of_a_shared_group_kills_the_child_alone() {
    let (tree, programs) = pinned();
    let (mut witness, control) = lifetime(&tree, &programs);
    // `expired` asserts the reaped direct child's signal exit.
    let (_, took) = expired(&tree, &programs, ProcessGroup::Shared, HELD_CHILD);
    witness.ready();
    witness.held();
    assert!(took < Duration::from_secs(3), "{took:?}");
    drop(control);
    witness.ended();
}

#[test]
fn an_escaped_fixture_is_released_when_its_control_owner_unwinds() {
    let (tree, programs) = pinned();
    let (mut witness, control) = lifetime(&tree, &programs);
    let mut reached_failure = false;
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _control = control;
        expired(&tree, &programs, ProcessGroup::Own, ESCAPED_CHILD);
        witness.ready();
        witness.held();
        reached_failure = true;
        panic!("deliberate assertion failure while the escaped writer survives");
    }));
    assert!(failed.is_err());
    assert!(
        reached_failure,
        "the escaped writer survived before unwinding"
    );
    witness.ended();
}

#[test]
fn an_escaped_fixture_starting_after_its_owner_unwinds_does_not_block() {
    let (tree, programs) = pinned();
    let (witness, control) = lifetime(&tree, &programs);
    let failed = std::panic::catch_unwind(|| {
        let _witness = witness;
        let _control = control;
        panic!("deliberate failure before either fixture opens its channel");
    });
    assert!(failed.is_err());
    // No witness reader or control owner remains. A late-starting escaped
    // descendant must nevertheless finish, and close the captured streams.
    let args = [OsStr::new(ESCAPED_CHILD)];
    let mut call = shell(&tree, &args);
    call.group = ProcessGroup::Own;
    let finished = programs.run(&call).expect("late fixture");
    assert_eq!(finished.exit, Exit::Code(0), "{finished:?}");
    assert_eq!(finished.stderr, b"");
}

/// Runs `script`, which creates the file `ready` once it is set up, with the interrupt deferred, notes an
/// interrupt from another thread once that file is there, and answers the result with the time from the note to
/// the return.
fn interrupted(
    tree: &TempTree,
    programs: &OsPrograms,
    group: ProcessGroup,
    timeout: Option<Duration>,
    script: &str,
) -> (Finished, Duration) {
    let interrupts = Interrupts::new();
    let ready = tree.root().join("ready");
    let args = [OsStr::new(script)];
    let mut call = shell(tree, &args);
    call.group = group;
    call.timeout = timeout;
    call.interrupts = Some(&interrupts);
    let (finished, took) = std::thread::scope(|scope| {
        let noted = scope.spawn(|| {
            eventually("the child is ready", || Path::exists(&ready));
            let deferred = interrupts.is_deferred();
            let at = Instant::now();
            interrupts.note();
            (at, deferred)
        });
        let finished = programs.run(&call).expect("run");
        let returned = Instant::now();
        let (at, deferred) = noted.join().expect("the noting thread");
        assert!(deferred, "the call defers while the child runs");
        (finished, returned.saturating_duration_since(at))
    });
    assert!(interrupts.pending());
    assert!(!interrupts.is_deferred());
    assert_eq!(finished.exit, Exit::Signal(9));
    (finished, took)
}

#[test]
fn an_interrupt_kills_all_fixture_writers_in_the_childs_own_group() {
    let (tree, programs) = pinned();
    let (mut witness, _control) = lifetime(&tree, &programs);

    let (finished, took) = interrupted(
        &tree,
        &programs,
        ProcessGroup::Own,
        Some(Duration::from_secs(30)),
        HELD_CHILD,
    );

    assert!(took < Duration::from_millis(200), "{took:?}");
    assert_eq!(finished.stderr, b"", "no timeout line");
    witness.ready();
    witness.ended();
}

#[test]
fn an_interrupt_kills_a_child_of_a_shared_group() {
    let (tree, programs) = pinned();

    let (finished, took) = interrupted(
        &tree,
        &programs,
        ProcessGroup::Shared,
        Some(Duration::from_secs(30)),
        "echo partial >&2; : > ready; exec sleep 60",
    );

    assert!(took < Duration::from_millis(200), "{took:?}");
    assert_eq!(finished.stderr, b"partial\n");
    // `interrupted` asserts the reaped direct child's signal exit.
}

#[test]
fn an_interrupt_ends_a_call_without_a_timeout_whose_child_holds_its_streams() {
    let (tree, programs) = pinned();

    let (_, took) = interrupted(
        &tree,
        &programs,
        ProcessGroup::Shared,
        None,
        ": > ready; exec sleep 60",
    );

    assert!(took < Duration::from_millis(200), "{took:?}");
}

#[test]
fn an_interrupt_ends_a_call_without_a_timeout_whose_child_closed_its_streams() {
    let (tree, programs) = pinned();

    let (_, took) = interrupted(
        &tree,
        &programs,
        ProcessGroup::Shared,
        None,
        "exec >&- 2>&-; : > ready; exec sleep 60",
    );

    assert!(took < Duration::from_millis(200), "{took:?}");
}

#[test]
fn a_call_that_defers_and_ends_by_itself_releases_the_interrupt() {
    let (tree, programs) = pinned();
    let interrupts = Interrupts::new();
    let args = [OsStr::new("echo done; exit 3")];
    let mut call = shell(&tree, &args);
    call.group = ProcessGroup::Own;
    call.timeout = None;
    call.interrupts = Some(&interrupts);

    let finished = programs.run(&call).expect("run");

    assert_eq!(finished.exit, Exit::Code(3));
    assert_eq!(finished.stdout, b"done\n");
    assert!(!interrupts.is_deferred());
    assert!(!interrupts.pending());
}

#[test]
fn a_call_that_cannot_start_releases_the_interrupt() {
    let (tree, programs) = pinned();
    let interrupts = Interrupts::new();
    // A word that holds `/` passes the lookup, so it is the start itself that fails.
    let args = [OsStr::new("./no-such-program")];
    let mut call = argv(&tree, &args);
    call.group = ProcessGroup::Shared;
    call.interrupts = Some(&interrupts);

    programs.run(&call).expect_err("no program");

    assert!(!interrupts.is_deferred());
}

#[test]
fn a_call_that_defers_in_the_inherited_group_is_refused_and_starts_nothing() {
    let (tree, programs) = pinned();
    let interrupts = Interrupts::new();
    let args = [OsStr::new(": > started")];
    let mut call = shell(&tree, &args);
    call.interrupts = Some(&interrupts);

    let error = programs.run(&call).expect_err("refused");

    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(!tree.root().join("started").exists());
    assert!(!interrupts.is_deferred());
}

#[test]
fn a_stream_refuses_a_group_and_the_interrupt_and_starts_nothing() {
    let (tree, programs) = pinned();
    let interrupts = Interrupts::new();
    let args = [OsStr::new(": > started")];
    for (group, interrupts) in [
        (ProcessGroup::Own, None),
        (ProcessGroup::Shared, None),
        (ProcessGroup::Inherit, Some(&interrupts)),
    ] {
        let mut call = shell(&tree, &args);
        call.group = group;
        call.interrupts = interrupts;

        let error = programs.stream(&call, &mut |_| {}).expect_err("refused");

        let StreamError::Start(error) = error else {
            panic!("a refusal is a start error in {group:?}");
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{group:?}");
        assert!(!tree.root().join("started").exists(), "{group:?}");
    }
}

/// Follows `script` in `group` until `stop` answers true or it ends, and answers how it ended with its lines.
fn followed(
    tree: &TempTree,
    programs: &OsPrograms,
    group: ProcessGroup,
    script: &str,
    stop: &(dyn Fn() -> bool + Sync),
) -> (Ended, Vec<Vec<u8>>) {
    let args = [OsStr::new(script)];
    let mut call = shell(tree, &args);
    call.group = group;
    let mut lines = Vec::new();
    let ended = programs
        .stream_until(&call, stop, &mut |line| lines.push(line.to_vec()))
        .expect("a followed call");
    (ended, lines)
}

/// A `stop` that turns true once `after` has passed from now.
fn stop_after(after: Duration) -> impl Fn() -> bool + Sync {
    let started = Instant::now();
    move || started.elapsed() >= after
}

#[test]
fn a_followed_child_that_ends_by_itself_answers_its_exit_after_its_lines() {
    let (tree, programs) = pinned();
    for (script, expected) in [
        (
            "echo one; echo two >&2; echo three",
            vec!["one", "two", "three"],
        ),
        ("printf 'one\\nlast'", vec!["one", "last"]),
    ] {
        let (ended, lines) = followed(&tree, &programs, ProcessGroup::Own, script, &|| false);

        assert_eq!(ended, Ended::Exit(Exit::Code(0)), "{script}");
        assert_eq!(
            lines,
            expected
                .iter()
                .map(|line| line.as_bytes().to_vec())
                .collect::<Vec<_>>(),
            "{script}"
        );
    }
}

#[test]
fn a_followed_line_is_delivered_while_the_child_runs() {
    let (tree, programs) = pinned();
    let args = [OsStr::new(
        "echo first; while [ ! -f acknowledged ]; do sleep 0.01; done; exit 3",
    )];

    let ended = programs
        .stream_until(&shell(&tree, &args), &|| false, &mut |_| {
            std::fs::write(tree.root().join("acknowledged"), b"yes")
                .expect("acknowledge live output");
        })
        .expect("a followed call");

    assert_eq!(ended, Ended::Exit(Exit::Code(3)));
}

#[test]
fn a_silent_child_that_is_asked_to_end_is_killed_and_reaped() {
    let (tree, programs) = pinned();
    let started = Instant::now();

    let (ended, lines) = followed(
        &tree,
        &programs,
        ProcessGroup::Inherit,
        "echo $$ > pid; exec sleep 60",
        &stop_after(Duration::from_millis(300)),
    );

    assert!(
        started.elapsed() < Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(ended, Ended::Stopped);
    assert!(lines.is_empty(), "{lines:?}");
    let pid = std::fs::read(tree.root().join("pid")).expect("the id of the child");
    let pid = Pid::from_raw(numbers(&pid)[0]).expect("a process id");
    // The system knows no child of that id to wait for once it is reaped.
    assert_eq!(
        waitpid(Some(pid), WaitOptions::NOHANG).expect_err("reaped"),
        Errno::CHILD
    );
}

#[test]
fn the_stop_kill_of_a_child_of_its_own_group_leaves_no_writer() {
    let (tree, programs) = pinned();
    let (mut witness, _control) = lifetime(&tree, &programs);
    // The background job holds the FIFO alone, and writes to it once it has it open.
    let script = "{ printf r; exec sleep 60; } > witness & wait";

    let reader = &witness.0;
    let ready = || matches!((&*reader).read(&mut [0]), Ok(1));
    let (ended, _) = followed(&tree, &programs, ProcessGroup::Own, script, &ready);

    assert_eq!(ended, Ended::Stopped);
    witness.ended();
}

#[test]
fn the_stop_kill_of_a_child_of_a_shared_group_ends_the_child_alone() {
    let (tree, programs) = pinned();
    let (mut witness, control) = lifetime(&tree, &programs);
    let ready = tree.root().join("ready");

    let (ended, _) = followed(&tree, &programs, ProcessGroup::Shared, HELD_CHILD, &|| {
        ready.exists()
    });

    assert_eq!(ended, Ended::Stopped);
    witness.ready();
    witness.held();
    drop(control);
    witness.ended();
}

#[test]
fn stop_is_called_while_a_followed_child_is_silent() {
    let (tree, programs) = pinned();
    // The second child has ended its output, so only its exit is waited for.
    for script in ["exec sleep 60", "exec >&- 2>&-; exec sleep 60"] {
        let calls = AtomicUsize::new(0);
        let done = stop_after(Duration::from_millis(600));

        let (ended, _) = followed(&tree, &programs, ProcessGroup::Own, script, &|| {
            calls.fetch_add(1, Ordering::Relaxed);
            done()
        });

        assert_eq!(ended, Ended::Stopped, "{script}");
        assert!(calls.load(Ordering::Relaxed) >= 6, "{script}: {calls:?}");
    }
}

#[test]
fn no_line_is_delivered_after_stop_answers_true() {
    let (tree, programs) = pinned();
    let args = [OsStr::new("printf 'one\\ntwo\\n'; exec sleep 60")];
    let delivered = AtomicUsize::new(0);

    let ended = programs
        .stream_until(
            &shell(&tree, &args),
            &|| delivered.load(Ordering::Relaxed) > 0,
            &mut |line| {
                assert_eq!(line, b"one");
                delivered.fetch_add(1, Ordering::Relaxed);
            },
        )
        .expect("a followed call");

    assert_eq!(ended, Ended::Stopped);
    assert_eq!(delivered.load(Ordering::Relaxed), 1);
}

#[test]
fn a_followed_child_past_its_deadline_ends_by_the_signal_after_its_partial_line() {
    let (tree, programs) = pinned();
    let args = [OsStr::new("printf partial; exec sleep 60")];
    let mut call = shell(&tree, &args);
    call.group = ProcessGroup::Own;
    call.timeout = Some(Duration::from_millis(300));
    let mut lines = Vec::new();

    let ended = programs
        .stream_until(&call, &|| false, &mut |line| lines.push(line.to_vec()))
        .expect("a followed call");

    assert_eq!(ended, Ended::Exit(Exit::Signal(9)));
    assert_eq!(lines, [b"partial"]);
}

#[test]
fn an_interrupt_of_a_followed_child_is_deferred_and_ends_it_after_its_partial_line() {
    let (tree, programs) = pinned();
    let interrupts = Interrupts::new();
    let ready = tree.root().join("ready");
    let args = [OsStr::new("printf partial; : > ready; exec sleep 60")];
    let mut call = shell(&tree, &args);
    call.group = ProcessGroup::Own;
    call.interrupts = Some(&interrupts);
    let seen_ready = AtomicUsize::new(0);
    let deferred = AtomicBool::new(false);
    // The output is written before `ready` exists, so the turn after the first call that sees it reads the
    // output, and the second such call notes the interrupt with the partial line already read.
    let note = || {
        if ready.exists() && seen_ready.fetch_add(1, Ordering::Relaxed) == 1 {
            deferred.store(interrupts.is_deferred(), Ordering::Relaxed);
            interrupts.note();
        }
        false
    };
    let mut lines = Vec::new();
    let started = Instant::now();

    let ended = programs
        .stream_until(&call, &note, &mut |line| lines.push(line.to_vec()))
        .expect("a followed call");

    assert_eq!(ended, Ended::Exit(Exit::Signal(9)));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "before the deadline"
    );
    assert!(
        deferred.load(Ordering::Relaxed),
        "the call defers while the child runs"
    );
    assert!(!interrupts.is_deferred());
    assert_eq!(lines, [b"partial"]);
}

#[test]
fn a_followed_call_that_defers_in_the_inherited_group_is_refused_and_starts_nothing() {
    let (tree, programs) = pinned();
    let interrupts = Interrupts::new();
    let args = [OsStr::new(": > started")];
    let mut call = shell(&tree, &args);
    call.interrupts = Some(&interrupts);

    let error = programs
        .stream_until(&call, &|| false, &mut |_| {})
        .expect_err("refused");

    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(!tree.root().join("started").exists());
    assert!(!interrupts.is_deferred());
}

#[test]
fn a_streamed_program_that_does_not_exist_is_a_start_error_that_delivers_no_line() {
    let (tree, programs) = pinned();
    let args = ["no-such-program-here"].map(OsStr::new);
    let call = argv(&tree, &args);
    let mut lines = 0;

    let error = programs
        .stream(&call, &mut |_| lines += 1)
        .expect_err("not started");

    assert!(matches!(error, StreamError::Start(_)), "{error:?}");
    assert_eq!(lines, 0);
}

#[test]
fn a_streamed_call_past_its_timeout_leaves_neither_the_shell_nor_its_child_alive() {
    let tree = TempTree::new().expect("tree");
    let mut invocation = tree.invocation(&std::env::current_exe().expect("test executable"));
    invocation.args = ["--ignored", "--exact", "streaming_timeout_writers_fixture"]
        .map(Into::into)
        .to_vec();
    invocation
        .env
        .set("WINTER_TEST_FIXTURE", "streaming_timeout_writers_fixture");
    invocation.env.set(
        "WINTER_TEST_TMPDIR",
        tree.root().join("tmp").to_str().expect("tree path"),
    );
    let observed = winter_workspace_test_support::invoke(invocation).expect("fixture");
    assert_eq!(
        observed.exit,
        winter_workspace_test_support::Exit::Code(0),
        "{observed:?}"
    );
}

#[test]
#[ignore]
fn streaming_timeout_writers_fixture() {
    if std::env::var("WINTER_TEST_FIXTURE").as_deref() != Ok("streaming_timeout_writers_fixture") {
        return;
    }
    let (tree, programs) = pinned();
    let (mut witness, _control) = lifetime(&tree, &programs);
    // Both shells hold the witness until terminated. Keep the release channel
    // held through the EOF assertion so natural fixture completion cannot pass.
    // Inherit invoke's owned group so its bounded cleanup contains regressions.
    let args = [OsStr::new(HELD_CHILD)];
    let call = shell(&tree, &args);

    let exit = programs.stream(&call, &mut |_| {}).expect("stream");

    assert_eq!(exit, Exit::Signal(9));
    witness.ready();
    witness.ended();
}
