//! What the destruction of an environment does to the nested workspaces it holds before it removes anything:
//! reads each child and the work in it that the removal would delete, destroys each child environment, and
//! stops the workspace services of each child; or, in a dry run, says what it would destroy and stop.
//!
//! [`audit`] learns what each child holds from its status read, and runs nothing else in one. [`losses`] is
//! pure. [`preview`] reports from what was audited and from each child's configuration, and runs nothing.
//! [`retire_envs`] and [`stop_services`] make one child call at a time, because a child's teardown removes
//! files.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::bootstrap::{Action, InitEvent};
use crate::config_model::ProjectRepository;
use crate::nested::Nesting;
use crate::nested::state::NestedState;
use crate::pins::outcome::rendered;
use crate::termination::RepoMessage;

/// The arguments that stop the workspace services of a child, the subcommand first.
const SERVICE_DOWN: [&str; 3] = ["service", "down", "workspace"];

/// One nested workspace of an environment, as its status read found it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Child<'c> {
    pub project: &'c ProjectRepository,
    /// The worktree of `project` in the environment.
    pub root: PathBuf,
    pub state: NestedState,
}

/// The options of the teardown that each child environment's destroy is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Forwarded {
    pub force: bool,
    pub strict: bool,
    pub provision_teardown: bool,
}

impl Forwarded {
    /// The arguments of the destroy of the child environment `env`, the subcommand first.
    fn destroy_args(self, env: &str) -> Vec<&str> {
        let mut args = vec!["env", "destroy", env];
        if self.force {
            args.push("--force");
        }
        if self.strict {
            args.push("--strict");
        }
        if !self.provision_teardown {
            args.push("--no-provision-teardown");
        }
        args
    }
}

/// What reading every child came to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Audit<'c> {
    /// Every child was read, in the order given.
    Read(Vec<Child<'c>>),
    /// The names of the projects whose child could not be read, in the order given.
    Unreadable(Vec<String>),
}

/// Reads the state of the nested workspace at each of `worktrees`, in order. One that cannot be read is handed
/// to `sink` as an error of its project, and the others are still read.
pub(crate) fn audit<'c>(
    nesting: &Nesting<'_>,
    worktrees: &[(&'c ProjectRepository, PathBuf)],
    sink: &mut dyn FnMut(InitEvent),
) -> Audit<'c> {
    let mut children = Vec::new();
    let mut unreadable = Vec::new();
    for &(project, ref root) in worktrees {
        match nesting.state(root) {
            Ok(state) => children.push(Child {
                project,
                root: root.clone(),
                state,
            }),
            Err(error) => {
                let name = &project.common.name;
                sink(InitEvent::RepoError {
                    repo: name.clone(),
                    error: format!("nested workspace state — {}", rendered(&error)),
                });
                unreadable.push(name.clone());
            }
        }
    }
    if unreadable.is_empty() {
        Audit::Read(children)
    } else {
        Audit::Unreadable(unreadable)
    }
}

/// The work of `children` that removing their worktrees would delete, as the entries of a refusal: first those
/// of uncommitted work, each naming the child's environments that hold it, then those of unpushed work, each
/// naming where in the child it is.
pub(crate) fn losses(children: &[Child<'_>]) -> (Vec<String>, Vec<String>) {
    let entry = |child: &Child<'_>, held: Vec<String>| {
        (!held.is_empty()).then(|| {
            let name = &child.project.common.name;
            format!("{name} (nested: {})", held.join(", "))
        })
    };
    let dirty = children
        .iter()
        .filter_map(|child| {
            let envs = child.state.envs.iter();
            let dirty = envs.filter(|env| !env.dirty.is_empty());
            entry(child, dirty.map(|env| env.name.clone()).collect())
        })
        .collect();
    let unpushed = children
        .iter()
        .filter_map(|child| entry(child, child.state.unpushed()))
        .collect();
    (dirty, unpushed)
}

/// Hands `sink` what the teardown would do in `children`: first each environment of each child that would be
/// destroyed, in the order of its state, then each child whose workspace services would be stopped because it
/// holds the configuration file of a service provider. A child for which that cannot be told is handed to `sink`
/// as an error of its project, and the others are still previewed. Answers whether it could be told for every
/// one.
pub(crate) fn preview(
    nesting: &Nesting<'_>,
    children: &[Child<'_>],
    sink: &mut dyn FnMut(InitEvent),
) -> bool {
    let action = |child: &Child<'_>, location: &Path, action, detail: &str| InitEvent::RepoAction {
        repo: child.project.common.name.clone(),
        location: location.display().to_string(),
        action,
        detail: detail.to_owned(),
    };
    for child in children {
        for env in &child.state.envs {
            let location = child.root.join(&env.name);
            sink(action(
                child,
                &location,
                Action::WouldDestroyNestedEnv,
                &env.name,
            ));
        }
    }
    let mut read = true;
    for child in children {
        match nesting.binds_service(&child.root) {
            Ok(true) => sink(action(
                child,
                &child.root,
                Action::WouldStopNestedServices,
                "",
            )),
            Ok(false) => {}
            Err(error) => {
                sink(InitEvent::RepoError {
                    repo: child.project.common.name.clone(),
                    error: format!("nested workspace services — {}", rendered(&error)),
                });
                read = false;
            }
        }
    }
    read
}

/// Destroys each environment of each of `children` with the child's own `env destroy`, in order, every one
/// attempted. What happens is handed to `sink` as it happens. Answers whether every one was destroyed.
pub(crate) fn retire_envs(
    nesting: &Nesting<'_>,
    children: &[Child<'_>],
    forwarded: Forwarded,
    sink: &mut dyn FnMut(InitEvent),
) -> bool {
    let mut retired = true;
    for child in children {
        let repo = &child.project.common.name;
        for env in &child.state.envs {
            let env = &env.name;
            let destroyed = call(
                nesting,
                child,
                &format!("winter-workspace env destroy {env}"),
                &forwarded.destroy_args(env),
                &format!("nested env {env}"),
                sink,
            );
            if destroyed {
                sink(action(
                    repo,
                    &child.root.join(env),
                    Action::NestedEnvDestroyed,
                    env.clone(),
                ));
            }
            retired &= destroyed;
        }
    }
    retired
}

/// Stops the workspace services of each of `children` that binds a service, in order, every one attempted.
/// What happens is handed to `sink` as it happens. Answers whether every one that had to stop did.
pub(crate) fn stop_services(
    nesting: &Nesting<'_>,
    children: &[Child<'_>],
    sink: &mut dyn FnMut(InitEvent),
) -> bool {
    const CONTEXT: &str = "nested workspace services";
    let command = format!("winter-workspace {}", SERVICE_DOWN.join(" "));
    let mut stopped = true;
    for child in children {
        let repo = &child.project.common.name;
        match nesting.binds_service(&child.root) {
            // `service down` fails where no provider is bound.
            Ok(false) => {}
            Ok(true) => {
                if call(nesting, child, &command, &SERVICE_DOWN, CONTEXT, sink) {
                    sink(action(
                        repo,
                        &child.root,
                        Action::NestedServicesStopped,
                        String::new(),
                    ));
                } else {
                    stopped = false;
                }
            }
            Err(error) => {
                sink(InitEvent::RepoError {
                    repo: repo.clone(),
                    error: format!("{CONTEXT} — {}", rendered(&error)),
                });
                stopped = false;
            }
        }
    }
    stopped
}

/// Runs `winter-workspace` with `args` in `child`, between the start and the completion of `command`, with its lines as
/// they arrive. Answers whether it exited 0. A call that cannot be made has no completion, and its error
/// follows `context`.
fn call(
    nesting: &Nesting<'_>,
    child: &Child<'_>,
    command: &str,
    args: &[&str],
    context: &str,
    sink: &mut dyn FnMut(InitEvent),
) -> bool {
    let repo = &child.project.common.name;
    sink(InitEvent::CmdStarted {
        repo: repo.clone(),
        command: command.to_owned(),
    });
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    let run = nesting.run(&child.root, &args, &mut |line| {
        sink(InitEvent::CmdOutputLine {
            repo: repo.clone(),
            line: line.to_owned(),
        });
    });
    let returncode = match run {
        Ok(returncode) => returncode,
        Err(error) => {
            sink(InitEvent::RepoError {
                repo: repo.clone(),
                error: format!("{context} — {}", rendered(&error)),
            });
            return false;
        }
    };
    sink(InitEvent::CmdCompleted {
        repo: repo.clone(),
        command: command.to_owned(),
        returncode,
    });
    if returncode == 0 {
        return true;
    }
    let message = RepoMessage::NestedCommandFailed {
        command: command.to_owned(),
        returncode,
    };
    sink(InitEvent::RepoError {
        repo: repo.clone(),
        error: message.to_string(),
    });
    false
}

fn action(repo: &str, location: &Path, action: Action, detail: String) -> InitEvent {
    InitEvent::RepoAction {
        repo: repo.to_owned(),
        location: location.display().to_string(),
        action,
        detail,
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Mutex;

    use super::*;
    use crate::config_model::RepositoryCommon;
    use crate::files::{MemoryFiles, OsFiles};
    use crate::nested::state::NestedEnv;
    use crate::ports::Ports;
    use crate::process::ProcessEnv;
    use crate::programs::{Call, Exit, Finished, RunPrograms, StreamError};
    use crate::trace::NoTrace;

    /// When each child call starts and ends, the status reads left out. A status read answers a document that
    /// reports the directory it runs in as its root.
    #[derive(Default)]
    struct Recording(Mutex<Vec<String>>);

    /// Ports whose status read answers and whose other calls cannot be started.
    struct Unstartable;

    impl RunPrograms for Unstartable {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            Recording::default().run(call)
        }

        fn stream(&self, _: &Call<'_>, _: &mut dyn FnMut(&[u8])) -> Result<Exit, StreamError> {
            Err(StreamError::Start(io::Error::other("no winter-workspace")))
        }
    }

    impl Recording {
        fn note(&self, entry: String) {
            self.0.lock().expect("the calls").push(entry);
        }
    }

    impl RunPrograms for Recording {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let document = serde_json::json!({
                "schema_version": 1, "workspace": {"root_path": call.cwd},
                "environments": [], "projects": [], "standalones": [],
            });
            Ok(Finished {
                exit: Exit::Code(0),
                stdout: document.to_string().into_bytes(),
                stderr: Vec::new(),
            })
        }

        fn stream(&self, call: &Call<'_>, _: &mut dyn FnMut(&[u8])) -> Result<Exit, StreamError> {
            let args: Vec<_> = call.args.iter().map(|arg| arg.to_string_lossy()).collect();
            let called = format!("{}: {}", call.cwd.display(), args.join(" "));
            self.note(format!("start {called}"));
            self.note(format!("end {called}"));
            Ok(Exit::Code(0))
        }
    }

    #[test]
    fn each_forwarded_option_is_appended_to_the_destroy_of_a_child_env() {
        let all = Forwarded {
            force: true,
            strict: true,
            provision_teardown: false,
        };
        assert_eq!(
            all.destroy_args("a"),
            [
                "env",
                "destroy",
                "a",
                "--force",
                "--strict",
                "--no-provision-teardown"
            ]
        );
        let none = Forwarded {
            force: false,
            strict: false,
            provision_teardown: true,
        };
        assert_eq!(none.destroy_args("a"), ["env", "destroy", "a"]);
    }

    #[test]
    fn a_child_call_that_cannot_be_made_has_no_completion_and_names_what_it_was_for() {
        let files = MemoryFiles::default()
            .with("/ws/alpha/web/.winter/config.toml", b"")
            .with("/ws/alpha/web/.winter/config/service-tmux/config.toml", b"")
            .with("/ws/alpha/api/.winter/config.toml", b"")
            .link(
                "/ws/alpha/api/.winter/config/service-tmux/config.toml",
                "config.toml",
            );
        let ports = Ports {
            files: &files,
            writer: &OsFiles,
            programs: &Unstartable,
            tracer: &NoTrace,
        };
        let snapshot = ProcessEnv::from_vars([]);
        let nesting = Nesting::new(&ports, &snapshot, Path::new("/ws"));
        let [web, api] = ["web", "api"].map(project);
        let children = [
            child(&web, vec![env("a", &[], &[])], &[]),
            child(&api, Vec::new(), &[]),
        ];
        let forwarded = Forwarded {
            force: false,
            strict: false,
            provision_teardown: true,
        };
        let mut events = Vec::new();

        assert!(!retire_envs(&nesting, &children, forwarded, &mut |event| {
            events.push(event);
        }));
        assert!(!stop_services(&nesting, &children, &mut |event| {
            events.push(event);
        }));

        let rows: Vec<_> = events
            .iter()
            .map(|event| match event {
                InitEvent::CmdStarted { repo, command } => format!("{repo} $ {command}"),
                InitEvent::RepoError { repo, error } => {
                    let context = error.split_once(" — ").map_or("", |(context, _)| context);
                    format!("{repo} error: {context}")
                }
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            rows,
            [
                "web $ winter-workspace env destroy a",
                "web error: nested env a",
                "web $ winter-workspace service down workspace",
                "web error: nested workspace services",
                "api error: nested workspace services",
            ]
        );
    }

    #[test]
    fn each_child_call_ends_before_the_next_starts() {
        let files = ["web", "api"]
            .iter()
            .fold(MemoryFiles::default(), |files, name| {
                let root = format!("/ws/alpha/{name}/.winter");
                files
                    .with(&format!("{root}/config.toml"), b"")
                    .with(&format!("{root}/config/service-tmux/config.toml"), b"")
            });
        let programs = Recording::default();
        // Neither phase writes anything, so the writer is never called.
        let ports = Ports {
            files: &files,
            writer: &OsFiles,
            programs: &programs,
            tracer: &NoTrace,
        };
        let snapshot = ProcessEnv::from_vars([]);
        let nesting = Nesting::new(&ports, &snapshot, Path::new("/ws"));
        let [web, api] = ["web", "api"].map(project);
        let two = vec![env("a", &[], &[]), env("b", &[], &[])];
        let children = [
            child(&web, two, &[]),
            child(&api, vec![env("a", &[], &[])], &[]),
        ];
        let forwarded = Forwarded {
            force: false,
            strict: false,
            provision_teardown: true,
        };

        assert!(retire_envs(&nesting, &children, forwarded, &mut |_| {}));
        assert!(stop_services(&nesting, &children, &mut |_| {}));

        let expected: Vec<String> = [
            "/ws/alpha/web: env destroy a",
            "/ws/alpha/web: env destroy b",
            "/ws/alpha/api: env destroy a",
            "/ws/alpha/web: service down workspace",
            "/ws/alpha/api: service down workspace",
        ]
        .iter()
        .flat_map(|called| [format!("start {called}"), format!("end {called}")])
        .collect();
        assert_eq!(*programs.0.lock().expect("the calls"), expected);
    }

    fn project(name: &str) -> ProjectRepository {
        ProjectRepository {
            common: RepositoryCommon {
                name: name.to_owned(),
                url: None,
                main_branch: "main".to_owned(),
                git_excludes: Vec::new(),
                cmd: Vec::new(),
                extension: false,
                load: None,
                entry: None,
            },
            explicit_name: true,
            pinned: false,
            nested: None,
        }
    }

    fn env(name: &str, dirty: &[&str], unpushed: &[&str]) -> NestedEnv {
        NestedEnv {
            name: name.to_owned(),
            dirty: dirty.iter().map(|&repo| repo.to_owned()).collect(),
            unpushed: unpushed.iter().map(|&entry| entry.to_owned()).collect(),
        }
    }

    fn child<'c>(
        project: &'c ProjectRepository,
        envs: Vec<NestedEnv>,
        checkouts: &[&str],
    ) -> Child<'c> {
        Child {
            project,
            root: PathBuf::from("/ws/alpha").join(&project.common.name),
            state: NestedState {
                envs,
                checkouts: checkouts.iter().map(|&entry| entry.to_owned()).collect(),
            },
        }
    }

    #[test]
    fn each_child_gives_one_entry_of_each_kind_it_holds_in_the_order_given() {
        let [web, api, idle] = ["web", "api", "idle"].map(project);
        let children = [
            child(
                &web,
                vec![
                    env("b", &["lib"], &["lib (unpushed branch)"]),
                    env("clean", &[], &[]),
                    env("a", &["app", "lib"], &[]),
                ],
                &["projects/lib (stashes)"],
            ),
            child(&idle, vec![env("a", &[], &[])], &[]),
            child(&api, vec![env("a", &["lib"], &[])], &[]),
        ];

        let (dirty, unpushed) = losses(&children);

        assert_eq!(dirty, ["web (nested: b, a)", "api (nested: a)"]);
        assert_eq!(
            unpushed,
            ["web (nested: b/lib (unpushed branch), projects/lib (stashes))"]
        );
    }

    #[test]
    fn no_child_loses_nothing() {
        assert_eq!(losses(&[]), (Vec::new(), Vec::new()));
    }
}
