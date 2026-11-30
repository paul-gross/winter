//! The provider host against isolated files and a child whose unreaped handle we own.

use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use winter_workspace_core::{OsProviderHost, ProviderHost, Signal, SignalError};
use winter_workspace_test_support::TempTree;

#[test]
fn filesystem_operations_preserve_the_provider_contract() {
    let tree = TempTree::new().expect("isolated tree");
    let host = OsProviderHost::new();
    let directory = tree.root().join("ws/private/nested");
    host.create_dir_all(&directory, 0o700)
        .expect("private directories");
    assert!(host.is_dir(&directory));
    assert_eq!(
        std::fs::metadata(&directory)
            .expect("directory metadata")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let file = directory.join("state");
    host.replace(&file, b"old").expect("initial state");
    host.replace(&file, b"new bytes").expect("replacement");
    assert_eq!(host.read(&file).expect("state bytes"), b"new bytes");
    assert!(!host.exists(&directory.join("state.tmp")));
    assert!(host.is_file(&file));
    host.create_dir(&file)
        .expect("an existing file also satisfies create_dir");
    let before = host.file_id(&file).expect("file identity");
    std::fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .expect("append handle")
        .write_all(b"!")
        .expect("append bytes");
    let after = host.file_id(&file).expect("identity after append");
    assert_eq!((after.dev, after.ino), (before.dev, before.ino));
    assert_eq!(before.len, 9);
    assert_eq!(after.len, 10);
    assert_eq!(host.read_from(&file, 4, 3).expect("bounded read"), b"byt");
    assert_eq!(host.read_from(&file, 8, 20).expect("tail"), b"s!");
    assert!(host.read_from(&file, 100, 3).expect("past end").is_empty());
    assert!(host.read_from(&file, 0, 0).expect("zero limit").is_empty());
    assert_eq!(
        host.list_dir(&directory).expect("directory entries"),
        [OsStr::new("state")]
    );
    host.remove(&file).expect("remove state");
    host.remove(&file).expect("remove absent state");
    assert_eq!(host.file_id(&file), None);
    host.remove_dir_all(&directory).expect("remove directory");
    host.remove_dir_all(&directory)
        .expect("remove absent directory");
    assert!(host.list_dir(&directory).expect("absent list").is_empty());
}

#[test]
fn executable_access_distinguishes_regular_file_permissions() {
    let tree = TempTree::new().expect("isolated tree");
    let host = OsProviderHost::new();
    let executable = tree.root().join("bin/provider");
    tree.executable(&executable, "#!/bin/sh\nexit 0\n")
        .expect("executable fixture");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))
        .expect("executable mode");
    let plain = tree.root().join("ws/plain");
    std::fs::write(&plain, b"not executable").expect("plain file");
    std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).expect("plain mode");
    assert!(host.is_executable(&executable));
    assert!(!host.is_executable(&plain));
    assert!(!host.is_executable(&tree.root().join("bin/missing")));
}

#[test]
fn lock_waits_for_the_other_guards_drop() {
    let tree = TempTree::new().expect("isolated tree");
    let path = tree.root().join("ws/provider.lock");
    let host = OsProviderHost::new();
    let guard = host.lock(&path).expect("first lock");
    let (ready_tx, ready_rx) = mpsc::channel();
    let (locked_tx, locked_rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        ready_tx.send(()).expect("announce lock attempt");
        let host = OsProviderHost::new();
        let _guard = host.lock(&path).expect("second lock");
        locked_tx.send(()).expect("announce acquired lock");
    });
    ready_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("waiter ready");
    assert_eq!(
        locked_rx.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout),
        "the second lock must not return while the first is held"
    );
    drop(guard);
    locked_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("dropping the first guard releases the lock");
    waiter.join().expect("lock waiter");
}

#[test]
fn process_observation_and_signals_are_confined_to_an_owned_child() {
    let tree = TempTree::new().expect("isolated tree");
    let host = OsProviderHost::new();
    assert_eq!(host.uid(), rustix::process::getuid().as_raw());
    let own = std::process::id();
    let cmdline = host.cmdline(own).expect("our command line");
    assert_eq!(
        cmdline.first().expect("binary argument"),
        std::env::current_exe()
            .expect("test binary")
            .as_os_str()
            .as_bytes()
    );

    let executable = tree.root().join("bin/owned-child");
    tree.executable(
        &executable,
        "#!/bin/sh\nprintf 'ready\\n' > ready\nexec sleep 60\n",
    )
    .expect("owned child fixture");
    let mut child = OwnedChild(
        Command::new(&executable)
            .current_dir(tree.root().join("ws"))
            .env_clear()
            .envs(tree.env().variables())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("start owned child"),
    );
    let pid = child.0.id();
    // No other thread owns a wait handle or a timeout for this child. Even if it
    // exits before Term, it remains unreaped and its PID cannot be reused.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok(ready) = std::fs::read_to_string(tree.root().join("ws/ready"))
            && ready == "ready\n"
        {
            break;
        }
        assert!(Instant::now() < deadline, "child readiness deadline");
        std::thread::sleep(Duration::from_millis(5));
    }
    let pids = host.pids();
    assert!(pids.contains(&own), "process table contains this test");
    assert!(pids.contains(&pid), "process table contains our child");
    let stat = host.stat(pid).expect("owned child's stat");
    assert_eq!(stat.ppid, own);
    assert_eq!(stat.pgrp, pid, "child leads its own group");
    assert!(!host.cmdline(pid).expect("owned child's command").is_empty());
    host.signal(pid, Signal::Probe).expect("live child");
    host.signal(pid, Signal::Term).expect("terminate our child");
    let deadline = Instant::now() + Duration::from_secs(3);
    let ended = loop {
        if let Some(ended) = child.0.try_wait().expect("wait for terminated child") {
            break ended;
        }
        assert!(Instant::now() < deadline, "child termination deadline");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(ended.signal(), Some(15));
    // Never probe after reaping: another process may now own this PID.
    // The separate private-namespace fixture safely exercises a post-reap probe.
}

#[test]
fn stat_accepts_non_utf8_comm_and_preserves_each_field() {
    let tree = TempTree::new().expect("isolated tree");
    let host = OsProviderHost::new();
    let name = OsStr::from_bytes(b"odd ) \xff");
    let executable = tree.root().join("bin").join(name);
    tree.executable(&executable, "#!/bin/sh\nkill -STOP $$\nexit 0\n")
        .expect("non-UTF-8 child fixture");
    let child = OwnedChild(
        Command::new(&executable)
            .current_dir(tree.root().join("ws"))
            .env_clear()
            .envs(tree.env().variables())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("start owned child"),
    );
    let pid = child.0.id();
    let deadline = Instant::now() + Duration::from_secs(3);
    // Observe the known fixture name, not the subject's last-parenthesis parser.
    // The child stops itself and remains stopped until its owning guard kills it.
    let prefix = [format!("{pid} (").as_bytes(), name.as_bytes(), b") "].concat();
    let fields = loop {
        let raw = std::fs::read(format!("/proc/{pid}/stat")).expect("owned child stat");
        if let Some(tail) = raw.strip_prefix(prefix.as_slice()) {
            let tail = std::str::from_utf8(tail).expect("numeric stat fields");
            if tail.starts_with("T ") {
                break tail
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
            }
        }
        assert!(
            Instant::now() < deadline,
            "child must stop with its non-UTF-8 name"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    let stat = host
        .stat(pid)
        .expect("non-UTF-8 comm is not a malformed stat");
    assert_eq!(stat.state, 'T', "self-stopped child");
    assert_eq!(stat.ppid, std::process::id());
    assert_eq!(stat.pgrp, pid);
    assert_eq!(
        stat.session,
        rustix::process::getsid(None)
            .expect("inherited session")
            .as_raw_pid() as u32
    );
    let start_ticks = fields[19].parse::<u64>().expect("kernel start ticks");
    assert!(start_ticks > 0);
    assert_eq!(stat.start_ticks, start_ticks, "kernel field 22");
}

#[test]
fn probe_reports_no_such_process_after_reaping_in_a_private_pid_namespace() {
    let tree = TempTree::new().expect("isolated tree");
    let mut invocation = tree.invocation(std::path::Path::new("/usr/bin/unshare"));
    invocation.args = [
        "--user",
        "--map-root-user",
        "--pid",
        "--fork",
        "--kill-child=KILL",
    ]
    .map(Into::into)
    .to_vec();
    invocation
        .args
        .push(std::env::current_exe().expect("test binary").into());
    invocation.args.extend(
        [
            "--ignored",
            "--exact",
            "reaped_probe_fixture",
            "--test-threads=1",
        ]
        .map(Into::into),
    );
    invocation
        .env
        .set("WINTER_TEST_FIXTURE", "reaped_probe_fixture");
    invocation.env.set(
        "WINTER_TEST_TMPDIR",
        tree.root().join("tmp").to_str().expect("tree path"),
    );
    invocation.timeout = Duration::from_secs(10);
    let observed =
        winter_workspace_test_support::invoke(invocation).expect("bounded PID namespace fixture");
    assert_eq!(
        observed.exit,
        winter_workspace_test_support::Exit::Code(0),
        "requires unprivileged user/PID namespaces: {observed:?}"
    );
}

#[test]
#[ignore]
fn reaped_probe_fixture() {
    if std::env::var("WINTER_TEST_FIXTURE").as_deref() != Ok("reaped_probe_fixture") {
        return;
    }
    assert_eq!(std::process::id(), 1, "must be private namespace init");
    let tree = TempTree::new().expect("isolated tree");
    let mut child = OwnedChild(
        Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .current_dir(tree.root().join("ws"))
            .env_clear()
            .envs(tree.env().variables())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("sole namespace child"),
    );
    let pid = child.0.id();
    assert!(child.0.wait().expect("reap sole child").success());
    // Only this test binary remains in the namespace, and it starts no more
    // processes. Outside processes cannot acquire this namespace-local PID.
    // No /proc reads: the inherited mount describes the outer namespace.
    assert!(matches!(
        OsProviderHost::new().signal(pid, Signal::Probe),
        Err(SignalError::NoSuchProcess)
    ));
}

struct OwnedChild(Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        // Child::kill does not signal a PID that this handle has already reaped.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
