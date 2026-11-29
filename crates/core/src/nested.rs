//! The calls into the CLI of a nested workspace: the environment a child of one is given, the refusals made
//! before one starts, the status read that verifies the child's root and reads what it holds, and the commands
//! run in a verified child.
//!
//! The environment comes from the snapshot of the invocation and the tracer port alone. [`Nesting`] reads the
//! files of a child and starts its `winter` through the ports it is handed; it writes nothing itself.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::Value;

use crate::config_file;
use crate::config_merge;
use crate::config_model;
use crate::ports::Ports;
use crate::process::ProcessEnv;
use crate::programs::{Call, Exit, Finished, Group, Program, Stdin};
use crate::termination::{ConfigError, RepoError, RepoMessage};
use crate::trace::{CommandTracer, TRACEPARENT, TRACESTATE};
use crate::workspace_files::{
    CONFIG_FILE, LOCAL_CONFIG_FILE, standalone_location, without_dot_parts,
};

use self::state::{NestedState, ShapeFault};

pub(crate) mod delegate;
pub(crate) mod state;
pub(crate) mod teardown;

/// The variable that holds the workspace roots of the nested calls an invocation runs in, outermost first,
/// joined with `:`.
pub const CHAIN: &str = "WINTER_NESTED_CHAIN";

/// The arguments of the status read, the subcommand first.
const STATUS_ARGS: [&str; 3] = ["ws", "status", "--json"];

/// How the environment of a child differs from that of the invocation: the names left out, and the values laid
/// over it. The names are removed first.
#[derive(Debug, Default)]
pub struct Scrub {
    pub remove: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

/// The snapshot without what ties a child to the enclosing workspace: its `WINTER_*` variables but the logging
/// and tracing ones, its virtual environment, and that environment's `bin` directory on `PATH`.
pub(crate) fn scrubbed(snapshot: &ProcessEnv) -> Scrub {
    let mut remove: Vec<OsString> = snapshot
        .names()
        .filter(|name| {
            let name = name.as_bytes();
            name.starts_with(b"WINTER_")
                && name != b"WINTER_LOG_LEVEL"
                && !name.starts_with(b"WINTER_OTEL_")
        })
        .map(OsStr::to_owned)
        .collect();
    remove.push("VIRTUAL_ENV".into());
    let mut env = Vec::new();
    if let (Some(virtual_env), Some(path)) = (snapshot.get("VIRTUAL_ENV"), snapshot.get("PATH")) {
        let dropped = without_dot_parts(&Path::new(virtual_env).join("bin"));
        let kept: Vec<&[u8]> = path
            .as_bytes()
            .split(|byte| *byte == b':')
            .filter(|entry| without_dot_parts(Path::new(OsStr::from_bytes(entry))) != dropped)
            .collect();
        env.push(("PATH".into(), OsString::from_vec(kept.join(&b':'))));
    }
    Scrub { remove, env }
}

/// The roots [`CHAIN`] of the snapshot holds, outermost first, its empty entries dropped. An absent variable
/// is an empty chain.
pub fn chain(snapshot: &ProcessEnv) -> Vec<PathBuf> {
    snapshot
        .get(CHAIN)
        .unwrap_or_default()
        .as_bytes()
        .split(|byte| *byte == b':')
        .filter(|entry| !entry.is_empty())
        .map(|entry| PathBuf::from(OsStr::from_bytes(entry)))
        .collect()
}

/// The environment of a nested CLI call: that of [`scrubbed`], then [`CHAIN`] holding the snapshot's chain and
/// `own_root`, then the trace context `tracer` gives a child. `own_root` is this invocation's workspace root,
/// which the caller hands in resolved. Without a trace context, `TRACEPARENT` and `TRACESTATE` stay as the
/// snapshot holds them.
pub fn child_environment(
    snapshot: &ProcessEnv,
    own_root: &Path,
    tracer: &dyn CommandTracer,
) -> Scrub {
    let mut scrub = scrubbed(snapshot);
    let mut roots = chain(snapshot);
    roots.push(own_root.to_owned());
    let roots: Vec<&[u8]> = roots
        .iter()
        .map(|root| root.as_os_str().as_bytes())
        .collect();
    scrub
        .env
        .push((CHAIN.into(), OsString::from_vec(roots.join(&b':'))));
    if let Some((traceparent, tracestate)) = tracer.child_context() {
        scrub.env.push((TRACEPARENT.into(), traceparent.into()));
        match tracestate {
            Some(tracestate) => scrub.env.push((TRACESTATE.into(), tracestate.into())),
            // An overlay cannot unset a name, and the snapshot's state belongs to another parent.
            None => scrub.remove.push(TRACESTATE.into()),
        }
    }
    scrub
}

/// The nested calls of one invocation. One value serves every such call, across the threads of a fan-out, and
/// remembers which roots a status read has verified; nothing is remembered beyond it.
///
/// Every method that starts the child's `winter` first runs the preflight, which starts nothing: this
/// invocation's own root must not be on the chain it was started with, nor must the child's root, and the child
/// must hold `.winter/config.toml`. Every failure is a [`RepoError`] whose `cwd` is the child's root.
pub struct Nesting<'p> {
    ports: &'p Ports<'p>,
    snapshot: &'p ProcessEnv,
    /// The workspace root of this invocation, resolved.
    own_root: PathBuf,
    /// The roots of the nested calls this invocation runs in, outermost first.
    chain: Vec<PathBuf>,
    /// The resolved roots a status read has verified.
    verified: Mutex<HashSet<PathBuf>>,
}

impl<'p> Nesting<'p> {
    /// The nested calls of the invocation with the environment `snapshot` in the workspace `own_root`.
    pub fn new(ports: &'p Ports<'p>, snapshot: &'p ProcessEnv, own_root: &Path) -> Self {
        Self {
            ports,
            snapshot,
            own_root: ports.files.resolve(own_root),
            chain: chain(snapshot),
            verified: Mutex::default(),
        }
    }

    /// What the nested workspace at `root` holds. The status of the child is read on every call, and verifies
    /// the root. The standalones the child declares and holds on disk are then read from its configuration, so
    /// that one its document leaves out is held as work of unknown state.
    pub fn state(&self, root: &Path) -> Result<NestedState, Box<RepoError>> {
        let resolved = self.preflight(root)?;
        let document = self.read_status(root, resolved)?;
        let present = self.present_standalones(root)?;
        state::parse(&document, &present).map_err(|fault| shape(root, fault))
    }

    /// Verifies the nested workspace at `root`: its status is read unless a read of this value has already
    /// verified the root it resolves to.
    pub fn ensure_verified(&self, root: &Path) -> Result<(), Box<RepoError>> {
        let resolved = self.preflight(root)?;
        if self.verified().contains(&resolved) {
            return Ok(());
        }
        self.read_status(root, resolved).map(drop)
    }

    /// Runs `winter` with `args` in the nested workspace at `root`, once [`Nesting::ensure_verified`] passes for
    /// it. The arguments reach the child as given, through no shell. Its stdout and stderr are one stream, handed
    /// to `line` a line at a time as it arrives, decoded with invalid bytes replaced. Answers the exit code, or
    /// minus the number of the signal that ended the child; a child that ends in failure is not an error here.
    pub fn run(
        &self,
        root: &Path,
        args: &[&OsStr],
        line: &mut dyn FnMut(&str),
    ) -> Result<i32, Box<RepoError>> {
        self.ensure_verified(root)?;
        self.start(root, args, |call| {
            self.ports
                .programs
                .stream(call, &mut |bytes| line(&String::from_utf8_lossy(bytes)))
        })
        .map(Exit::number)
    }

    /// Whether the configuration of the nested workspace at `root`, the local file laid over the shared one,
    /// binds a service provider. Only the two files are read: nothing is started and no preflight runs, and an
    /// absent file holds no key.
    pub fn binds_service(&self, root: &Path) -> Result<bool, Box<RepoError>> {
        let merged = self.child_config(root)?;
        Ok(config_model::capabilities(&merged)
            .iter()
            .any(|(slot, _)| slot == "service"))
    }

    /// The refusals made before any nested call, in order. Answers `root` resolved.
    fn preflight(&self, root: &Path) -> Result<PathBuf, Box<RepoError>> {
        // A misresolved child stops here, so it cannot fan out to its siblings.
        if self.on_chain(&self.own_root) {
            return Err(refusal(
                root,
                RepoMessage::OwnRootOnChain {
                    own: self.own_root.clone(),
                    root: root.to_owned(),
                },
            ));
        }
        let resolved = self.ports.files.resolve(root);
        if self.on_chain(&resolved) {
            return Err(refusal(
                root,
                RepoMessage::RootOnChain {
                    root: root.to_owned(),
                },
            ));
        }
        if !self.ports.files.is_file(&root.join(CONFIG_FILE)) {
            return Err(refusal(
                root,
                RepoMessage::NoNestedConfig {
                    root: root.to_owned(),
                },
            ));
        }
        Ok(resolved)
    }

    /// Whether an entry of the chain is `resolved`, byte for byte.
    fn on_chain(&self, resolved: &Path) -> bool {
        self.chain
            .iter()
            .any(|entry| entry.as_os_str() == resolved.as_os_str())
    }

    fn verified(&self) -> MutexGuard<'_, HashSet<PathBuf>> {
        // The set only grows, one whole root at a time, so a panic elsewhere leaves it usable.
        self.verified.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `winter ws status --json` in `root` and answers its document, once that has the shape of schema
    /// version 1 and reports `resolved` as its root; `resolved` is then verified. Exit 1 is how a status with
    /// something to report ends, so it is read as exit 0 is.
    fn read_status(&self, root: &Path, resolved: PathBuf) -> Result<Value, Box<RepoError>> {
        let finished = self.run_status(root)?;
        if !matches!(finished.exit, Exit::Code(0 | 1)) {
            return Err(status_failed(root, &finished));
        }
        let document: Value = serde_json::from_slice(&finished.stdout).map_err(|error| {
            refusal(
                root,
                RepoMessage::NestedStatusNotJson {
                    root: root.to_owned(),
                    cause: error.to_string(),
                },
            )
        })?;
        let reported = state::reported_root(&document).map_err(|fault| shape(root, fault))?;
        // A relative path names no root: resolving it would read it from `/`.
        let matches = reported.is_some_and(|reported| {
            let reported = Path::new(reported);
            reported.is_absolute() && self.ports.files.resolve(reported) == resolved
        });
        if !matches {
            return Err(refusal(
                root,
                RepoMessage::NestedRootMismatch {
                    root: root.to_owned(),
                    reported: reported.map(str::to_owned),
                },
            ));
        }
        // A child whose document cannot be read whole is not verified.
        state::parse(&document, &[]).map_err(|fault| shape(root, fault))?;
        self.verified().insert(resolved);
        Ok(document)
    }

    fn run_status(&self, root: &Path) -> Result<Finished, Box<RepoError>> {
        let args = STATUS_ARGS.map(OsStr::new);
        self.start(root, &args, |call| self.ports.programs.run(call))
    }

    /// Starts `winter` with `args` in `root` the way `how` does, with the environment of a child, the stdin of
    /// the invocation, and no timeout.
    fn start<T>(
        &self,
        root: &Path,
        args: &[&OsStr],
        how: impl FnOnce(&Call<'_>) -> io::Result<T>,
    ) -> Result<T, Box<RepoError>> {
        let scrub = child_environment(self.snapshot, &self.own_root, self.ports.tracer);
        let remove: Vec<&OsStr> = scrub.remove.iter().map(OsString::as_os_str).collect();
        let env: Vec<(&OsStr, &OsStr)> = scrub
            .env
            .iter()
            .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
            .collect();
        how(&Call {
            program: Program::Winter,
            args,
            cwd: root,
            timeout: None,
            env: &env,
            remove: &remove,
            stdin: Stdin::Inherit,
            group: Group::Inherit,
            interrupts: None,
        })
        .map_err(|error| {
            let mut command = Program::Winter.name().to_owned();
            for arg in args {
                command.push(' ');
                command.push_str(&arg.to_string_lossy());
            }
            refusal(
                root,
                RepoMessage::NestedNotStarted {
                    command,
                    root: root.to_owned(),
                    cause: error.to_string(),
                },
            )
        })
    }

    /// The names of the standalones the nested workspace at `root` declares, in merged order, whose location
    /// exists.
    fn present_standalones(&self, root: &Path) -> Result<Vec<String>, Box<RepoError>> {
        let merged = self.child_config(root)?;
        Ok(config_model::standalone_checkouts(&merged)
            .filter(|(name, path)| {
                self.ports
                    .files
                    .exists(&standalone_location(root, name, path))
            })
            .map(|(name, _)| name.to_owned())
            .collect())
    }

    /// The two configuration files of the nested workspace at `root`, the local one laid over the shared one.
    /// An absent file holds no key.
    fn child_config(&self, root: &Path) -> Result<toml::Table, Box<RepoError>> {
        let read = |file: &str| {
            let path = root.join(file);
            config_file::read(self.ports.files, &path)
                .map_err(|error| config_unreadable(root, &path, &error))
        };
        let shared = read(CONFIG_FILE)?;
        let local = read(LOCAL_CONFIG_FILE)?;
        // The merge refuses only a value of the shared file.
        config_merge::merge(shared, local).map_err(|error| {
            let path = root.join(CONFIG_FILE);
            unreadable(root, &path, error.to_string())
        })
    }
}

/// The refusal of the configuration file at `path` for the nested workspace at `root`.
fn unreadable(root: &Path, path: &Path, cause: String) -> Box<RepoError> {
    refusal(
        root,
        RepoMessage::NestedConfigUnreadable {
            path: path.to_owned(),
            cause,
        },
    )
}

/// [`unreadable`] for a file that could not be loaded; its cause is told without the path, which the refusal
/// names already.
fn config_unreadable(root: &Path, path: &Path, error: &ConfigError) -> Box<RepoError> {
    let cause = match error {
        ConfigError::FileRead { cause, .. } => cause.to_string(),
        other => other.to_string(),
    };
    unreadable(root, path, cause)
}

/// The error of a nested call in `root` that carries no detail of a program run.
fn refusal(root: &Path, message: RepoMessage) -> Box<RepoError> {
    Box::new(RepoError {
        message,
        program: None,
        subcommand: None,
        args: Vec::new(),
        cwd: Some(root.to_owned()),
        exit: None,
        stderr: None,
    })
}

fn shape(root: &Path, fault: ShapeFault) -> Box<RepoError> {
    refusal(
        root,
        RepoMessage::NestedStatusShape {
            root: root.to_owned(),
            detail: fault.0,
        },
    )
}

/// The error of a status read that ended otherwise than with exit 0 or 1, with the call and what it wrote to
/// its stderr.
fn status_failed(root: &Path, finished: &Finished) -> Box<RepoError> {
    let stderr = String::from_utf8_lossy(&finished.stderr);
    let stderr = stderr.trim();
    let mut args = STATUS_ARGS.iter().map(|&arg| arg.to_owned());
    Box::new(RepoError {
        message: RepoMessage::NestedStatusFailed {
            root: root.to_owned(),
        },
        program: Some(Program::Winter.name().to_owned()),
        subcommand: args.next(),
        args: args.collect(),
        cwd: Some(root.to_owned()),
        exit: Some(finished.exit.number()),
        stderr: (!stderr.is_empty()).then(|| stderr.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use super::*;
    use crate::files::{MemoryFiles, OsFiles, ReadFiles};
    use crate::programs::{Call, Exit, Finished, Group, OsPrograms, Program, RunPrograms, Stdin};
    use crate::trace::{NoTrace, TraceLog};

    /// A tracer whose child context is the one given.
    struct Context(Option<(&'static str, Option<&'static str>)>);

    impl CommandTracer for Context {
        fn command_started(&self, _: &[String], _: TraceLog) {}

        fn child_context(&self) -> Option<(String, Option<String>)> {
            let (parent, state) = self.0?;
            Some((parent.to_owned(), state.map(str::to_owned)))
        }
    }

    /// The whole environment a nested CLI call receives from the program port.
    fn received(
        pairs: &[(&str, &str)],
        own_root: &Path,
        tracer: &dyn CommandTracer,
    ) -> BTreeMap<String, String> {
        let snapshot = env(pairs);
        let scrub = child_environment(&snapshot, own_root, tracer);
        let remove: Vec<&OsStr> = scrub.remove.iter().map(OsString::as_os_str).collect();
        let set: Vec<(&OsStr, &OsStr)> = scrub
            .env
            .iter()
            .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
            .collect();
        OsPrograms::new(&snapshot, false)
            .composed(&Call {
                program: Program::Winter,
                args: &[],
                cwd: Path::new("/child"),
                timeout: None,
                env: &set,
                remove: &remove,
                stdin: Stdin::Inherit,
                group: Group::Inherit,
                interrupts: None,
            })
            .into_iter()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect()
    }

    /// What a start of the child was given: its arguments, working directory, stdin, and timeout.
    type Started = (Vec<OsString>, PathBuf, Stdin, Option<Duration>);

    /// A program port that starts nothing: it notes each call, and answers a status read of `/child`.
    #[derive(Default)]
    struct Recording(Mutex<Vec<Started>>);

    impl Recording {
        fn note(&self, call: &Call<'_>) {
            assert_eq!(call.program, Program::Winter);
            self.0.lock().expect("the calls").push((
                call.args.iter().map(|&arg| arg.to_owned()).collect(),
                call.cwd.to_owned(),
                call.stdin,
                call.timeout,
            ));
        }
    }

    impl RunPrograms for Recording {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            self.note(call);
            let document = br#"{"schema_version": 1, "workspace": {"root_path": "/child"},
                "environments": [], "projects": [], "standalones": []}"#;
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: document.to_vec(),
                stderr: Vec::new(),
            })
        }

        fn stream(&self, call: &Call<'_>, _: &mut dyn FnMut(&[u8])) -> io::Result<Exit> {
            self.note(call);
            Ok(Exit::Code(0))
        }
    }

    #[test]
    fn every_nested_call_inherits_stdin_and_has_no_timeout() {
        let files = MemoryFiles::default().with("/child/.winter/config.toml", b"");
        let snapshot = env(&[]);
        let programs = Recording::default();
        // A nested call writes nothing, so the writer is never called.
        let ports = Ports {
            files: &files,
            writer: &OsFiles,
            programs: &programs,
            tracer: &NoTrace,
        };
        let args = ["ws", "init"].map(OsStr::new);

        let code = Nesting::new(&ports, &snapshot, Path::new("/own")).run(
            Path::new("/child"),
            &args,
            &mut |_| {},
        );

        assert_eq!(code, Ok(0));
        let started = |args: &[&str]| -> Started {
            (
                args.iter().map(OsString::from).collect(),
                "/child".into(),
                Stdin::Inherit,
                None,
            )
        };
        assert_eq!(
            *programs.0.lock().expect("the calls"),
            [started(&STATUS_ARGS), started(&["ws", "init"])]
        );
    }

    /// What `binds_service` answers for the child at `/child` of `files`.
    fn bound(files: &MemoryFiles) -> Result<bool, Box<RepoError>> {
        let snapshot = env(&[]);
        let programs = OsPrograms::new(&snapshot, false);
        // The read writes nothing and starts nothing, so the writer and the programs are never called.
        let ports = Ports {
            files,
            writer: &OsFiles,
            programs: &programs,
            tracer: &NoTrace,
        };
        Nesting::new(&ports, &snapshot, Path::new("/own")).binds_service(Path::new("/child"))
    }

    const SHARED: &str = "/child/.winter/config.toml";
    const LOCAL: &str = "/child/.winter/config.local.toml";

    #[test]
    fn a_service_named_as_a_string_or_in_an_array_is_bound() {
        for text in [
            "service = 'tmux'",
            "service = ['docker']",
            "service = ['', 'docker']",
        ] {
            let text = format!("[capabilities]\n{text}\n");
            let files = MemoryFiles::default().with(SHARED, text.as_bytes());

            assert_eq!(bound(&files), Ok(true), "{text}");
        }
    }

    #[test]
    fn no_named_service_is_none_bound() {
        for text in [
            "[capabilities]\nservice = ''\n",
            "[capabilities]\nservice = []\n",
            "[capabilities]\nservice = ['']\n",
            "[capabilities]\nservice = 7\n",
            "[capabilities]\nagent = 'claude'\n",
            "capabilities = 'tmux'\n",
            "service = 'tmux'\n",
        ] {
            let files = MemoryFiles::default().with(SHARED, text.as_bytes());

            assert_eq!(bound(&files), Ok(false), "{text}");
        }
        assert_eq!(bound(&MemoryFiles::default().dir("/child")), Ok(false));
    }

    #[test]
    fn the_local_file_is_laid_over_the_shared_one() {
        let binding = b"[capabilities]\nservice = 'tmux'\n";
        for (shared, local, held) in [
            (
                &b"[capabilities]\nagent = 'claude'\n"[..],
                &binding[..],
                true,
            ),
            (b"", binding, true),
            (binding, b"[capabilities]\nservice = []\n", false),
            (binding, b"[capabilities]\nagent = 'claude'\n", true),
        ] {
            let files = MemoryFiles::default()
                .with(SHARED, shared)
                .with(LOCAL, local);

            assert_eq!(bound(&files), Ok(held), "{shared:?} {local:?}");
        }
        assert_eq!(
            bound(&MemoryFiles::default().with(LOCAL, binding)),
            Ok(true)
        );
    }

    #[test]
    fn a_config_file_that_is_not_toml_is_unreadable() {
        for file in [SHARED, LOCAL] {
            let files = MemoryFiles::default().with(file, b"[capabilities\n");

            let error = bound(&files).expect_err("a refusal");

            assert!(
                matches!(
                    &error.message,
                    RepoMessage::NestedConfigUnreadable { path, .. } if path == Path::new(file)
                ),
                "{error:?}"
            );
            assert_eq!(error.cwd.as_deref(), Some(Path::new("/child")));
        }
    }

    #[test]
    fn an_absent_chain_is_empty_and_empty_entries_are_dropped() {
        assert_eq!(chain(&env(&[])), Vec::<PathBuf>::new());
        assert_eq!(chain(&env(&[(CHAIN, "")])), Vec::<PathBuf>::new());
        assert_eq!(
            chain(&env(&[(CHAIN, "a::b:")])),
            ["a", "b"].map(PathBuf::from)
        );
    }

    #[test]
    fn the_childs_chain_is_the_snapshots_then_the_own_root() {
        for (pairs, held) in [
            (&[(CHAIN, "/outer::/middle:")][..], "/outer:/middle:/own"),
            (&[], "/own"),
        ] {
            let environment = received(pairs, Path::new("/own"), &NoTrace);

            assert_eq!(environment[CHAIN], held);
        }
    }

    #[test]
    fn a_chain_that_is_not_utf_8_keeps_its_bytes() {
        let snapshot =
            ProcessEnv::from_vars([(CHAIN.into(), OsString::from_vec(b"/outer\xff".to_vec()))]);

        let scrub = child_environment(&snapshot, Path::new("/own"), &NoTrace);

        let held = OsString::from_vec(b"/outer\xff:/own".to_vec());
        assert_eq!(scrub.env, [(OsString::from(CHAIN), held)]);
    }

    #[test]
    fn a_root_reached_through_a_link_is_written_as_the_caller_resolved_it() {
        let files = MemoryFiles::default()
            .dir("/real/own")
            .link("/via", "/real/own");

        let environment = received(&[], &files.resolve(Path::new("/via")), &NoTrace);

        assert_eq!(environment[CHAIN], "/real/own");
    }

    #[test]
    fn a_nested_call_sees_nothing_of_the_enclosing_workspace_and_keeps_the_locale() {
        let environment = received(
            &[
                ("WINTER_ENV", "alpha"),
                ("WINTER_WORKSPACE", "/ws"),
                ("WINTER_LAUNCH_TIME", "1700000000000000000"),
                ("WINTER_LOG_LEVEL", "debug"),
                ("WINTER_OTEL_EXPORTER_OTLP_ENDPOINT", "x"),
                ("VIRTUAL_ENV", "/venv"),
                ("PATH", "/venv/bin:/bin"),
                ("LANGUAGE", "de"),
                ("LC_ALL", "de_DE.UTF-8"),
            ],
            Path::new("/own"),
            &NoTrace,
        );

        let expected = [
            ("GIT_SSH_COMMAND", environment["GIT_SSH_COMMAND"].as_str()),
            ("LANGUAGE", "de"),
            ("LC_ALL", "de_DE.UTF-8"),
            ("PATH", "/bin"),
            ("WINTER_LOG_LEVEL", "debug"),
            (CHAIN, "/own"),
            ("WINTER_OTEL_EXPORTER_OTLP_ENDPOINT", "x"),
        ];
        let held: Vec<(&str, &str)> = environment
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(held, expected);
    }

    #[test]
    fn the_trace_context_of_the_tracer_replaces_that_of_the_snapshot() {
        let snapshot = [("TRACEPARENT", "outer-parent"), ("TRACESTATE", "outer=1")];
        for (context, parent, state) in [
            (Some(("parent", Some("own=2"))), "parent", Some("own=2")),
            (Some(("parent", None)), "parent", None),
            (None, "outer-parent", Some("outer=1")),
        ] {
            let environment = received(&snapshot, Path::new("/own"), &Context(context));

            assert_eq!(environment["TRACEPARENT"], parent, "{context:?}");
            assert_eq!(
                environment.get("TRACESTATE").map(String::as_str),
                state,
                "{context:?}"
            );
        }
    }

    fn env(pairs: &[(&str, &str)]) -> ProcessEnv {
        ProcessEnv::from_vars(
            pairs
                .iter()
                .map(|&(name, value)| (name.into(), value.into())),
        )
    }

    fn path_of(virtual_env: &str, path: &str) -> OsString {
        let scrub = scrubbed(&env(&[("VIRTUAL_ENV", virtual_env), ("PATH", path)]));
        let [(name, value)] = scrub.env.as_slice() else {
            panic!("one variable: {:?}", scrub.env);
        };
        assert_eq!(name, "PATH");
        value.clone()
    }

    #[test]
    fn every_spelling_of_the_virtual_environments_bin_leaves_the_path() {
        for virtual_env in ["/venv", "/venv/", "/./venv", "/other/../venv"] {
            let path = "/venv/./bin:/a:/venv/bin/:/venv//bin:/venv/lib/../bin:/../venv/bin:/b";

            assert_eq!(path_of(virtual_env, path), "/a:/b", "{virtual_env}");
        }
    }

    #[test]
    fn the_entries_that_stay_keep_their_bytes_and_their_order() {
        let path = "/a/./x/::/venv/bin/sub:venv/bin:../venv/bin:/venv";

        assert_eq!(path_of("/venv", path), path);
    }

    #[test]
    fn the_path_stays_unless_both_the_virtual_environment_and_the_path_are_held() {
        for pairs in [&[("PATH", "/venv/bin")], &[("VIRTUAL_ENV", "/venv")]] {
            let scrub = scrubbed(&env(pairs));

            assert!(scrub.env.is_empty(), "{:?}", scrub.env);
            assert_eq!(scrub.remove, ["VIRTUAL_ENV"]);
        }
    }

    #[test]
    fn the_enclosing_workspaces_variables_are_removed_but_the_logging_and_tracing_ones() {
        let scrub = scrubbed(&env(&[
            ("WINTER_ENV", "alpha"),
            ("WINTER_NESTED_CHAIN", "/ws"),
            ("WINTER_LOG_LEVEL", "debug"),
            ("WINTER_OTEL_ENDPOINT", "x"),
            ("HOME", "/home/a"),
        ]));
        let mut remove = scrub.remove;
        remove.sort();

        assert_eq!(remove, ["VIRTUAL_ENV", "WINTER_ENV", "WINTER_NESTED_CHAIN"]);
    }
}
