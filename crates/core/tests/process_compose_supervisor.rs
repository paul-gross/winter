//! The process-compose supervisor over the operating system's program port and host, against a stand-in
//! `process-compose` of the test's tree.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use winter_workspace_core::{
    Diagnostics, Log, OsPrograms, OsProviderHost, PcCallEnvironment, PcFailure, PcInstance,
    PcScope, PcSupervisor, ProcessEnv, pc_inspect, pc_launch, pc_presence,
};
use winter_workspace_test_support::TempTree;

#[path = "support/in_process.rs"]
mod in_process;

use in_process::RefusingHttp;

/// A tree whose snapshot finds programs in its own `bin/` alone.
struct Fixture {
    tree: TempTree,
    snapshot: ProcessEnv,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tree = TempTree::new().expect("isolated tree");
        let root = tree.root().join("workspace");
        std::fs::create_dir_all(root.join("alpha")).expect("scope root");
        let mut env = tree.env();
        env.set("PATH", tree.root().join("bin").to_str().expect("utf-8"));
        let snapshot = ProcessEnv::from_vars(
            env.variables()
                .map(|(name, value)| (name.to_owned(), value.to_owned())),
        );
        Self {
            tree,
            snapshot,
            root,
        }
    }

    /// Writes the stand-in: shell builtins only. It records the arguments of each call, one a line, in the
    /// next free file of `calls/`; `up` leaves a file at its socket path, and a list call answers no process.
    fn with_stand_in(self) -> Self {
        let script = format!(
            "#!/bin/sh\n\
             calls='{calls}'\n\
             n=0\n\
             while [ -e \"$calls/$n\" ]; do n=$((n + 1)); done\n\
             printf '%s\\n' \"$@\" > \"$calls/$n\"\n\
             case \"$1\" in\n\
             up) : > \"$6\" ;;\n\
             -U) [ \"$5\" = list ] && printf '[]\\n' ;;\n\
             esac\n\
             exit 0\n",
            calls = self.tree.root().join("calls").display()
        );
        self.tree
            .executable(&self.tree.root().join("bin/process-compose"), &script)
            .expect("stand-in");
        self
    }

    fn host(&self) -> OsProviderHost<'static> {
        OsProviderHost::new(
            self.root.clone(),
            "/opt/winter/bin/winter-workspace".into(),
            &RefusingHttp,
        )
    }

    /// Runs `act` with a supervisor over the operating system's program port; nothing may be written.
    fn supervising<T>(&self, act: impl FnOnce(&mut PcSupervisor<'_, '_>) -> T) -> T {
        let programs = OsPrograms::new(&self.snapshot, false);
        let mut err = Vec::new();
        let answer = {
            let mut diagnostics = Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            };
            act(&mut PcSupervisor {
                programs: &programs,
                environment: PcCallEnvironment::Base,
                diagnostics: &mut diagnostics,
                root: &self.root,
            })
        };
        assert_eq!(String::from_utf8_lossy(&err), "");
        answer
    }

    /// The arguments the stand-in recorded for its call `index`.
    fn call(&self, index: usize) -> Vec<String> {
        let path = self.tree.root().join("calls").join(index.to_string());
        std::fs::read_to_string(path)
            .expect("a recorded call")
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

fn text(path: &Path) -> &str {
    path.to_str().expect("utf-8")
}

#[test]
fn without_the_program_presence_is_binary_missing() {
    let fixture = Fixture::new();
    assert_eq!(
        pc_presence(&fixture.snapshot, &fixture.root, &fixture.host()),
        Err(PcFailure::BinaryMissing { left: None })
    );
}

#[test]
fn with_the_stand_in_presence_holds() {
    let fixture = Fixture::new().with_stand_in();
    assert_eq!(
        pc_presence(&fixture.snapshot, &fixture.root, &fixture.host()),
        Ok(())
    );
}

#[test]
fn the_list_call_reaches_the_program_with_the_socket() {
    let fixture = Fixture::new().with_stand_in();
    let socket = PcScope::of(&fixture.root, "alpha")
        .state_dir()
        .join("pc.sock");
    std::fs::create_dir_all(socket.parent().expect("state directory")).expect("state directory");
    std::fs::write(&socket, b"").expect("socket file");
    let host = fixture.host();
    let instance = fixture.supervising(|sup| pc_inspect(&socket, sup, &host));
    assert_eq!(
        instance,
        Ok(PcInstance::Live {
            socket: socket.clone(),
            processes: Vec::new(),
        })
    );
    assert_eq!(
        fixture.call(0),
        ["-U", "-u", text(&socket), "process", "list", "-o", "json"]
    );
}

#[test]
fn launch_makes_the_directory_of_the_socket_private() {
    let fixture = Fixture::new().with_stand_in();
    let scope = PcScope::of(&fixture.root, "alpha");
    let directory = fixture.tree.root().join("tmp/winter-pc-1000");
    let socket = directory.join("0123456789abcdef.sock");
    let host = fixture.host();
    assert_eq!(
        fixture.supervising(|sup| pc_launch(&scope, &socket, sup, &host)),
        Ok(())
    );
    let mode = std::fs::metadata(&directory)
        .expect("socket directory")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    let state = scope.state_dir();
    assert_eq!(
        fixture.call(0),
        [
            "up",
            "-D",
            "-t=false",
            "-U",
            "-u",
            text(&socket),
            "-f",
            text(&state.join("config.json")),
            "-L",
            text(&state.join("daemon.log")),
        ]
    );
    assert_eq!(fixture.call(1)[3..5], ["process", "list"]);
}
