//! `service logs` with no provider built in: what its arguments and each provider configuration of a fixture
//! workspace are answered with. And what a follow of a stand-in provider leaves running once it is interrupted.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use time::OffsetDateTime;
use winter_workspace_core::{
    Backend, Call, ConfigError, DeclaredService, Diagnostics, DispatchPorts, DoctorCheck,
    Ended as Streamed, Exit, FileId, Interrupts, LaunchEnvironment, LockGuard, Log, LogOptions,
    LogRequest, LogSink, LogsEnd, OsFiles, OsPrograms, ProcStat, ProcessEnv, ProcessGroup, Program,
    ProviderFailure, ProviderHost, ProviderInvocation, RemovedKey, RunPrograms, ServiceProvider,
    Signal, SignalError, StatusDocument, Stdin, Tail, Target, Termination, load_workspace,
    service_logs,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

/// One `service logs` with `args` in a fixture workspace of the configuration `config` that holds an empty file
/// at each of `files`, with the workspace root. The run changed nothing in the tree.
fn logs_of(config: &str, files: &[&str], args: &[&str]) -> (Ended, String) {
    let tree = TempTree::new().expect("a tree");
    let mut builder = WorkspaceBuilder::new(&tree).config(config);
    for file in files {
        builder = builder.file(file, b"");
    }
    let root = builder.build().expect("a workspace").root;
    let before = snapshot(&root);

    let ended = InProcess::new(&[&["service", "logs"], args].concat())
        .cwd(&root)
        .run();

    assert_eq!(snapshot(&root), before);
    (ended, root.display().to_string())
}

fn assert_usage_error(args: &[&str]) {
    let (ended, _) = logs_of("", &[], args);

    assert_eq!(
        ended.termination.exit_code(),
        2,
        "{args:?}: {:?}",
        ended.termination
    );
    assert_eq!(ended.stdout, "");
}

#[test]
fn with_no_pattern_it_is_a_usage_error() {
    assert_usage_error(&[]);
}

#[test]
fn an_invalid_option_value_is_a_usage_error() {
    for option in [
        ["--tail", "0"],
        ["--tail", "x"],
        ["--since", "yesterday"],
        ["--until", "yesterday"],
    ] {
        assert_usage_error(&[&["alpha/api"][..], &option].concat());
    }
}

#[test]
fn with_no_provider_configuration_it_names_the_three_paths() {
    let (ended, root) = logs_of("", &[], &["alpha/api"]);

    ended.assert_refused("logs");
    for backend in ["docker", "process-compose", "tmux"] {
        let path = format!("{root}/.winter/config/service-{backend}/config.toml");
        assert!(ended.stderr.contains(&path), "{}", ended.stderr);
    }
}

#[test]
fn a_follow_with_no_provider_configuration_is_refused_the_same_way() {
    let (ended, root) = logs_of("", &[], &["--follow", "alpha/api"]);

    ended.assert_refused("logs --follow");
    for backend in ["docker", "process-compose", "tmux"] {
        let path = format!("{root}/.winter/config/service-{backend}/config.toml");
        assert!(ended.stderr.contains(&path), "{}", ended.stderr);
    }
}

#[test]
fn a_configuration_under_the_old_name_alone_names_both_paths() {
    let old = ".winter/config/winter-service-tmux/config.toml";
    let (ended, root) = logs_of("", &[old], &["alpha/api"]);

    ended.assert_refused("logs");
    for name in ["winter-service-tmux", "service-tmux"] {
        let path = format!("{root}/.winter/config/{name}/config.toml");
        assert!(ended.stderr.contains(&path), "{}", ended.stderr);
    }
}

#[test]
fn a_configuration_that_does_not_load_is_its_config_error() {
    let (ended, _) = logs_of("[capabilities]\n", &[], &["alpha/api"]);

    assert!(
        matches!(
            &ended.termination,
            Termination::Config(error)
                if matches!(**error, ConfigError::RemovedKey(RemovedKey::Capabilities))
        ),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.stdout, "");
    assert_eq!(ended.stderr, "");
}

/// A host whose clock stands still and which nothing else is asked of.
struct ScriptedHost;

impl ProviderHost for ScriptedHost {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
    }
    fn is_dir(&self, _: &Path) -> bool {
        unimplemented!()
    }
    fn is_file(&self, _: &Path) -> bool {
        unimplemented!()
    }
    fn is_executable(&self, _: &Path) -> bool {
        unimplemented!()
    }
    fn exists(&self, _: &Path) -> bool {
        unimplemented!()
    }
    fn read(&self, _: &Path) -> io::Result<Vec<u8>> {
        unimplemented!()
    }
    fn create_dir(&self, _: &Path) -> io::Result<()> {
        unimplemented!()
    }
    fn create_dir_all(&self, _: &Path, _: u32) -> io::Result<()> {
        unimplemented!()
    }
    fn replace(&self, _: &Path, _: &[u8]) -> io::Result<()> {
        unimplemented!()
    }
    fn remove(&self, _: &Path) -> io::Result<()> {
        unimplemented!()
    }
    fn remove_dir_all(&self, _: &Path) -> io::Result<()> {
        unimplemented!()
    }
    fn list_dir(&self, _: &Path) -> io::Result<Vec<OsString>> {
        unimplemented!()
    }
    fn file_id(&self, _: &Path) -> Option<FileId> {
        unimplemented!()
    }
    fn read_from(&self, _: &Path, _: u64, _: usize) -> io::Result<Vec<u8>> {
        unimplemented!()
    }
    fn lock(&self, _: &Path) -> io::Result<LockGuard> {
        unimplemented!()
    }
    fn uid(&self) -> u32 {
        unimplemented!()
    }
    fn pids(&self) -> Vec<u32> {
        unimplemented!()
    }
    fn cmdline(&self, _: u32) -> Option<Vec<Vec<u8>>> {
        unimplemented!()
    }
    fn stat(&self, _: u32) -> Option<ProcStat> {
        unimplemented!()
    }
    fn signal(&self, _: u32, _: Signal) -> Result<(), SignalError> {
        unimplemented!()
    }
    fn monotonic(&self) -> Duration {
        unimplemented!()
    }
    fn sleep(&self, _: Duration) {
        unimplemented!()
    }
    fn os(&self) -> &'static str {
        unimplemented!()
    }
}

/// A provider whose `logs` follows, through `stream_until`, a child that holds the FIFO `witness`, and notes
/// the interrupt itself once that child has written to it.
struct Follower {
    witness: File,
    cwd: PathBuf,
}

/// A shell call of `args` in `cwd` in `group`, ended after `timeout`.
fn shell<'a>(
    cwd: &'a Path,
    args: &'a [&'a OsStr],
    group: ProcessGroup,
    timeout: Duration,
) -> Call<'a> {
    Call {
        program: Program::Shell,
        args,
        cwd,
        timeout: Some(timeout),
        stdin: Stdin::Null,
        remove: &[],
        env: &[],
        group,
        interrupts: None,
    }
}

impl ServiceProvider for Follower {
    fn backend(&self) -> Backend {
        Backend::Tmux
    }

    fn logs(
        &self,
        call: &mut ProviderInvocation<'_, '_>,
        _: &[String],
        _: &LogOptions,
        _: &mut dyn LogSink,
    ) -> Result<(), ProviderFailure> {
        // The background job alone holds the FIFO.
        let args = [OsStr::new("{ printf r; exec sleep 60; } > witness & wait")];
        // Past the timeout the child ends by the deadline and not by the stop, which the answer tells apart.
        let child = shell(&self.cwd, &args, ProcessGroup::Own, Duration::from_secs(20));
        let interrupts = call.interrupts;
        let stop = || {
            if matches!((&self.witness).read(&mut [0]), Ok(1)) {
                interrupts.note();
            }
            interrupts.pending()
        };
        match call.programs.stream_until(&child, &stop, &mut |_| {}) {
            Ok(Streamed::Stopped) => Ok(()),
            other => Err(ProviderFailure {
                exit: 1,
                message: format!("the follow was not stopped: {other:?}"),
            }),
        }
    }

    fn declared(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
    ) -> Result<Vec<DeclaredService>, ProviderFailure> {
        unimplemented!()
    }
    fn up(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
        _: &Target,
        _: &LaunchEnvironment,
        _: Duration,
    ) -> Result<(), ProviderFailure> {
        unimplemented!()
    }
    fn down(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
        _: &Target,
        _: &LaunchEnvironment,
    ) -> Result<(), ProviderFailure> {
        unimplemented!()
    }
    fn status(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
        _: &Target,
        _: &LaunchEnvironment,
    ) -> Result<StatusDocument, ProviderFailure> {
        unimplemented!()
    }
    fn restart(
        &self,
        _: &mut ProviderInvocation<'_, '_>,
        _: &[String],
    ) -> Result<(), ProviderFailure> {
        unimplemented!()
    }
    fn doctor(&self, _: &mut ProviderInvocation<'_, '_>) -> Vec<DoctorCheck> {
        unimplemented!()
    }
    fn env_state(&self, _: &Path, _: &str) -> Vec<PathBuf> {
        unimplemented!()
    }
}

#[test]
fn an_interrupt_during_a_follow_leaves_no_writer_of_the_followed_childs_fifo() {
    let tree = TempTree::new().expect("a tree");
    let root = WorkspaceBuilder::new(&tree)
        .config("")
        .file(".winter/config/service-tmux/config.toml", b"")
        .build()
        .expect("a workspace")
        .root;
    let snapshot = ProcessEnv::from_vars(
        tree.env()
            .variables()
            .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    let programs = OsPrograms::new(&snapshot, false);

    let args = [OsStr::new("mkfifo witness")];
    let made = programs
        .run(&shell(
            tree.root(),
            &args,
            ProcessGroup::Inherit,
            Duration::from_secs(5),
        ))
        .expect("mkfifo");
    assert_eq!(made.exit, Exit::Code(0), "{made:?}");
    // A reader opens at once while another handle holds the FIFO, and reads end of file once no writer is left.
    let path = tree.root().join("witness");
    let anchor = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .expect("witness anchor");
    let witness = File::open(&path).expect("witness reader");
    rustix::io::ioctl_fionbio(&witness, true).expect("a nonblocking witness");
    drop(anchor);

    let follower = Follower {
        witness: witness.try_clone().expect("a second handle"),
        cwd: tree.root().to_owned(),
    };
    let providers: Vec<Box<dyn ServiceProvider>> = vec![Box::new(follower)];
    let workspace = load_workspace(&OsFiles, &root).expect("a workspace");
    let interrupts = Interrupts::new();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let answer = service_logs(
        &DispatchPorts {
            providers: &providers,
            workspace: &workspace,
            snapshot: &snapshot,
            files: &OsFiles,
            host: &ScriptedHost,
            programs: &programs,
            interrupts: &interrupts,
        },
        &mut Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        },
        &["alpha/api".to_owned()],
        &LogRequest {
            tail: Tail::All,
            since: None,
            until: None,
            timestamps: false,
            follow: true,
        },
        &mut out,
    );

    let Ok(LogsEnd::Ran {
        failures,
        interrupted,
        ..
    }) = answer
    else {
        panic!("not run: {answer:?}");
    };
    assert!(interrupted);
    assert!(failures.is_empty(), "{failures:?}");
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match (&witness).read(&mut [0]) {
            Ok(0) => break,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            other => panic!("read the witness: {other:?}"),
        }
        assert!(Instant::now() < deadline, "a writer of the witness is left");
        std::thread::sleep(Duration::from_millis(5));
    }
}
