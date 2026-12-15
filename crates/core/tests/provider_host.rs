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

#[path = "support/in_process.rs"]
mod in_process;

use in_process::RefusingHttp;

#[test]
fn filesystem_operations_preserve_the_provider_contract() {
    let tree = TempTree::new().expect("isolated tree");
    let host = OsProviderHost::new(
        tree.root().to_path_buf(),
        "/opt/winter/bin/winter-workspace".into(),
        &RefusingHttp,
    );
    let directory = tree.root().join("workspace/private/nested");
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
    let host = OsProviderHost::new(
        tree.root().to_path_buf(),
        "/opt/winter/bin/winter-workspace".into(),
        &RefusingHttp,
    );
    let executable = tree.root().join("bin/provider");
    tree.executable(&executable, "#!/bin/sh\nexit 0\n")
        .expect("executable fixture");
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))
        .expect("executable mode");
    let plain = tree.root().join("workspace/plain");
    std::fs::write(&plain, b"not executable").expect("plain file");
    std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).expect("plain mode");
    assert!(host.is_executable(&executable));
    assert!(!host.is_executable(&plain));
    assert!(!host.is_executable(&tree.root().join("bin/missing")));
}

#[test]
fn lock_waits_for_the_other_guards_drop() {
    let tree = TempTree::new().expect("isolated tree");
    let path = tree.root().join("workspace/provider.lock");
    let root = tree.root().to_path_buf();
    let host = OsProviderHost::new(
        root.clone(),
        "/opt/winter/bin/winter-workspace".into(),
        &RefusingHttp,
    );
    let guard = host.lock(&path).expect("first lock");
    let (ready_tx, ready_rx) = mpsc::channel();
    let (locked_tx, locked_rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        ready_tx.send(()).expect("announce lock attempt");
        let host = OsProviderHost::new(
            root,
            "/opt/winter/bin/winter-workspace".into(),
            &RefusingHttp,
        );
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
    let host = OsProviderHost::new(
        tree.root().to_path_buf(),
        "/opt/winter/bin/winter-workspace".into(),
        &RefusingHttp,
    );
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
            .current_dir(tree.root().join("workspace"))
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
        if let Ok(ready) = std::fs::read_to_string(tree.root().join("workspace/ready"))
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
    // The separate process-group fixture safely exercises a post-reap probe.
}

#[test]
fn stat_accepts_non_utf8_comm_and_preserves_each_field() {
    let tree = TempTree::new().expect("isolated tree");
    let host = OsProviderHost::new(
        tree.root().to_path_buf(),
        "/opt/winter/bin/winter-workspace".into(),
        &RefusingHttp,
    );
    let name = OsStr::from_bytes(b"odd ) \xff");
    let executable = tree.root().join("bin").join(name);
    tree.executable(&executable, "#!/bin/sh\nkill -STOP $$\nexit 0\n")
        .expect("non-UTF-8 child fixture");
    let child = OwnedChild(
        Command::new(&executable)
            .current_dir(tree.root().join("workspace"))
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
fn probe_reports_no_such_process_after_reaping_with_its_process_group_held() {
    let tree = TempTree::new().expect("isolated tree");
    let host = OsProviderHost::new(
        tree.root().to_path_buf(),
        "/opt/winter/bin/winter-workspace".into(),
        &RefusingHttp,
    );
    let stopped_child = |group: u32| {
        let child = OwnedChild(
            Command::new("/bin/sh")
                .args(["-c", "kill -STOP $$; exit 0"])
                .current_dir(tree.root().join("workspace"))
                .env_clear()
                .envs(tree.env().variables())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(group.try_into().expect("process-group ID fits pid_t"))
                .spawn()
                .expect("owned process-group member"),
        );
        let pid = child.0.id();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let stat = host.stat(pid).expect("owned child's stat");
            assert_eq!(stat.ppid, std::process::id());
            assert_eq!(stat.pgrp, if group == 0 { pid } else { group });
            if stat.state == 'T' {
                break;
            }
            assert!(Instant::now() < deadline, "child must stop itself");
            std::thread::sleep(Duration::from_millis(5));
        }
        child
    };
    let mut leader = stopped_child(0);
    let pid = leader.0.id();
    let holder = stopped_child(pid);
    leader.0.kill().expect("kill owned stopped leader");
    let deadline = Instant::now() + Duration::from_secs(3);
    let ended = loop {
        if let Some(ended) = leader.0.try_wait().expect("reap owned leader") {
            break ended;
        }
        assert!(Instant::now() < deadline, "leader termination deadline");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(ended.signal(), Some(9));
    // Linux retains the numeric PID while any PIDTYPE still uses it: the live,
    // stopped sibling holds PIDTYPE_PGID after the leader's PIDTYPE_PID is gone.
    // A positive-PID probe therefore finds no process, but cannot hit a reused
    // PID. Keep the holder owned and unreaped until after that direct probe.
    // It is our direct child, with no competing waiter; even if it exits, its
    // unreaped group membership reserves the ID. Never wait on it before probing.
    let stat = host.stat(holder.0.id()).expect("owned group holder");
    assert_eq!(stat.state, 'T');
    assert_eq!(stat.pgrp, pid);
    assert!(matches!(
        host.signal(pid, Signal::Probe),
        Err(SignalError::NoSuchProcess)
    ));
    drop(holder);
}

struct OwnedChild(Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        // Child::kill does not signal a PID that this handle has already reaped.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn working_directory_is_the_one_the_host_was_given() {
    let tree = TempTree::new().expect("isolated tree");
    let host = OsProviderHost::new(
        tree.root().join("workspace"),
        "/opt/winter/bin/winter-workspace".into(),
        &RefusingHttp,
    );
    assert_eq!(host.working_dir(), tree.root().join("workspace"));
}

#[test]
fn writable_directory_needs_a_directory_with_write_access() {
    let tree = TempTree::new().expect("isolated tree");
    let host = OsProviderHost::new(
        tree.root().to_path_buf(),
        "/opt/winter/bin/winter-workspace".into(),
        &RefusingHttp,
    );
    let directory = tree.root().join("workspace/open");
    host.create_dir_all(&directory, 0o700).expect("directory");
    let file = directory.join("file");
    std::fs::write(&file, b"bytes").expect("file");
    let locked = tree.root().join("workspace/locked");
    host.create_dir_all(&locked, 0o700)
        .expect("locked directory");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).expect("mode");
    assert!(host.is_writable_dir(&directory));
    assert!(!host.is_writable_dir(&file));
    assert!(!host.is_writable_dir(&locked));
    assert!(!host.is_writable_dir(&tree.root().join("workspace/missing")));
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).expect("restore");
}
