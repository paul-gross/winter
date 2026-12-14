//! The scopes of one `winter lint` run and the `--changed` file set.
//!
//! Reads only: no file is written and no lock is taken. The only child processes are the git reads of
//! `--changed`.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::checks::{LintScope, LintScopeKind, strip};
use crate::config_load;
use crate::config_model::Workspace;
use crate::diagnostics::{self, Diagnostics, Record};
use crate::environments;
use crate::files::ReadFiles;
use crate::git;
use crate::lint::LintError;
use crate::logging::Level;
use crate::pattern_match::{fnmatchcase, is_glob};
use crate::ports::Ports;
use crate::process::ProcessEnv;
use crate::programs::Exit;
use crate::state_registry;
use crate::termination::{ConfigError, InternalError, LintScopeError};
use crate::trace::ENV_ATTRIBUTE;
use crate::workspace_files::{PROJECTS_DIR, location};

/// The variable that names the directory the invocation started in.
const INVOCATION_CWD: &str = "WINTER_INVOCATION_CWD";

/// The origin of the records this module writes.
const ORIGIN: &str = "lint";

/// The words `Exclusive` gives for the three ways to select scopes, in order.
const NAME_GIVEN: &str = "a scope name";
const ALL_GIVEN: &str = "--all";
const CHANGED_GIVEN: &str = "--changed";

/// What `winter lint` was asked to cover.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Request {
    pub names: Vec<String>,
    pub all: bool,
    pub changed: bool,
}

/// One resolved scope with the header a human report gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub scope: LintScope,
    pub label: String,
}

/// The answer of [`resolve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Scopes(Vec<Resolved>),
    /// Every name was a glob and none matched.
    NoMatch,
}

/// The directory the invocation started in: a non-empty `WINTER_INVOCATION_CWD` as given, else `cwd`.
pub fn invocation_cwd(env: &ProcessEnv, cwd: &Path) -> PathBuf {
    match env.get(INVOCATION_CWD) {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => cwd.to_path_buf(),
    }
}

/// Sets the `winter.workspace.env` trace attribute when exactly one environment matches the leading segments of
/// `names`. Reads only and never fails: a configuration or an environment listing that cannot be read is one
/// Debug record.
pub fn report_env(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    cwd: &Path,
    names: &[String],
) {
    let segments: Vec<&str> = names
        .iter()
        .map(|name| name.split('/').next().unwrap_or_default())
        .filter(|segment| !segment.is_empty() && *segment != "workspace")
        .collect();
    if segments.is_empty() {
        return;
    }
    let listed = config_load::load(ports.files, cwd)
        .map_err(|error| error.to_string())
        .and_then(|workspace| {
            environments_of(ports.files, &workspace).map_err(|error| error.to_string())
        });
    let envs = match listed {
        Ok(envs) => envs,
        Err(cause) => {
            debug(
                diagnostics,
                &format!("could not report the command's target env: {cause}"),
            );
            return;
        }
    };
    let mut matching = envs
        .iter()
        .filter(|env| segments.iter().any(|segment| fnmatchcase(env, segment)));
    if let (Some(only), None) = (matching.next(), matching.next()) {
        ports.tracer.set_command_attribute(ENV_ATTRIBUTE, only);
    }
}

/// The scopes `request` selects. `cwd` is the process directory and `invocation` the directory the invocation
/// started in, kept as given.
pub fn resolve(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    workspace: &Workspace,
    cwd: &Path,
    invocation: &Path,
    request: &Request,
) -> Result<Resolution, LintError> {
    let given: Vec<&'static str> = [
        (!request.names.is_empty(), NAME_GIVEN),
        (request.all, ALL_GIVEN),
        (request.changed, CHANGED_GIVEN),
    ]
    .into_iter()
    .filter_map(|(present, word)| present.then_some(word))
    .collect();
    if given.len() > 1 {
        return Err(LintError::Scope(LintScopeError::Exclusive { given }));
    }
    if request.changed {
        return changed(ports, diagnostics, workspace, cwd, invocation).map(single);
    }
    let envs = environments_of(ports.files, workspace)?;
    if !request.names.is_empty() {
        return named(workspace, &envs, &request.names);
    }
    if request.all {
        return Ok(single(all(workspace, &envs)));
    }
    Ok(single(default(
        ports.files,
        workspace,
        &envs,
        cwd,
        invocation,
    )))
}

fn single(resolved: Resolved) -> Resolution {
    Resolution::Scopes(vec![resolved])
}

/// The environments present, by index.
fn environments_of(files: &dyn ReadFiles, workspace: &Workspace) -> Result<Vec<String>, LintError> {
    let registry = state_registry::read_in_order(files, &workspace.root)
        .map_err(|error: ConfigError| LintError::Config(Box::new(error)))?;
    environments::present(files, &workspace.root, &workspace.config, &registry)
        .map_err(|error: InternalError| LintError::Internal(Box::new(error)))
}

/// The worktree of each project in the environment `env`, present or not.
fn worktrees(workspace: &Workspace, env: &str) -> Vec<PathBuf> {
    workspace
        .config
        .project_repositories
        .iter()
        .map(|project| location(&workspace.root, &Path::new(env).join(&project.common.name)))
        .collect()
}

fn env_scope(workspace: &Workspace, env: &str) -> Resolved {
    Resolved {
        scope: LintScope {
            kind: LintScopeKind::Env,
            paths: worktrees(workspace, env),
        },
        label: format!("env: {env}"),
    }
}

fn all(workspace: &Workspace, envs: &[String]) -> Resolved {
    Resolved {
        scope: LintScope {
            kind: LintScopeKind::All,
            paths: envs
                .iter()
                .flat_map(|env| worktrees(workspace, env))
                .collect(),
        },
        label: "all envs".to_owned(),
    }
}

/// The environment the invocation directory is inside, else all of them.
fn default(
    files: &dyn ReadFiles,
    workspace: &Workspace,
    envs: &[String],
    cwd: &Path,
    invocation: &Path,
) -> Resolved {
    let inside = files.resolve(&cwd.join(invocation));
    let root = files.resolve(&workspace.root);
    let first = inside
        .strip_prefix(&root)
        .ok()
        .and_then(|below| below.components().next())
        .and_then(|part| part.as_os_str().to_str())
        .filter(|part| envs.iter().any(|env| env == part));
    match first {
        Some(env) => env_scope(workspace, env),
        None => all(workspace, envs),
    }
}

/// One scope per name: the literal names, then the project and environment names the globs match.
fn named(
    workspace: &Workspace,
    envs: &[String],
    names: &[String],
) -> Result<Resolution, LintError> {
    let projects: BTreeSet<&str> = workspace
        .config
        .project_repositories
        .iter()
        .map(|project| project.common.name.as_str())
        .collect();
    let literal: BTreeSet<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| !is_glob(name))
        .collect();
    let mut resolved: Vec<&str> = literal.iter().copied().collect();
    if names.iter().any(|name| is_glob(name)) {
        let matched: BTreeSet<&str> = projects
            .iter()
            .copied()
            .chain(envs.iter().map(String::as_str))
            .filter(|name| !literal.contains(name))
            .filter(|name| names.iter().any(|given| fnmatchcase(name, given)))
            .collect();
        resolved.extend(matched);
    }
    if resolved.is_empty() {
        return Ok(Resolution::NoMatch);
    }
    let mut scopes = Vec::with_capacity(resolved.len());
    for name in resolved {
        let is_project = projects.contains(name);
        let is_env = envs.iter().any(|env| env == name);
        scopes.push(match (is_project, is_env) {
            (true, true) => {
                return Err(LintError::Scope(LintScopeError::Ambiguous {
                    name: name.to_owned(),
                }));
            }
            (true, false) => Resolved {
                scope: LintScope {
                    kind: LintScopeKind::Repo,
                    paths: vec![location(
                        &workspace.root,
                        &Path::new(PROJECTS_DIR).join(name),
                    )],
                },
                label: format!("repo: {name}"),
            },
            (false, true) => env_scope(workspace, name),
            (false, false) => {
                return Err(LintError::Scope(LintScopeError::Unknown {
                    name: name.to_owned(),
                }));
            }
        });
    }
    Ok(Resolution::Scopes(scopes))
}

/// The `--changed` scope of the repository the invocation directory is in.
fn changed(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    workspace: &Workspace,
    cwd: &Path,
    invocation: &Path,
) -> Result<Resolved, LintError> {
    let not_in_repository = || {
        LintError::Scope(LintScopeError::NotInRepository {
            cwd: invocation.to_path_buf(),
        })
    };
    let top = git_read(
        ports,
        diagnostics,
        cwd,
        invocation,
        &["rev-parse", "--show-toplevel"],
    )
    .map(|text| strip(&text).to_owned())
    .filter(|text| !text.is_empty())
    .ok_or_else(not_in_repository)?;
    let top = PathBuf::from(top);

    let dirty = git_read(
        ports,
        diagnostics,
        cwd,
        &top,
        &["--no-optional-locks", "status", "--porcelain", "-z"],
    )
    .map(|text| porcelain_paths(&text))
    .unwrap_or_default();

    let unpushed = base(ports, diagnostics, cwd, &top, &workspace.config.main_branch)
        .and_then(|base| {
            git_read(
                ports,
                diagnostics,
                cwd,
                &top,
                &["diff", "--name-only", "-z", &format!("{base}..HEAD")],
            )
        })
        .map(|text| {
            text.split('\0')
                .filter(|field| !field.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let mut seen = BTreeSet::new();
    let paths = dirty
        .into_iter()
        .chain(unpushed)
        .filter(|relative| seen.insert(relative.clone()))
        .map(|relative| location(&top, Path::new(&relative)))
        .collect();
    let name = top
        .file_name()
        .unwrap_or_else(|| OsStr::new(""))
        .to_string_lossy();
    Ok(Resolved {
        scope: LintScope {
            kind: LintScopeKind::Changed,
            paths,
        },
        label: format!("changed ({name})"),
    })
}

/// What unpushed commits are measured against: the upstream, else `origin/<main_branch>`, else nothing.
fn base(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    cwd: &Path,
    top: &Path,
    main_branch: &str,
) -> Option<String> {
    let upstream = git_read(
        ports,
        diagnostics,
        cwd,
        top,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    )
    .map(|text| strip(&text).to_owned())
    .filter(|text| !text.is_empty());
    if upstream.is_some() {
        return upstream;
    }
    let main = format!("origin/{main_branch}");
    git_read(
        ports,
        diagnostics,
        cwd,
        top,
        &["rev-parse", "--verify", "--quiet", &main],
    )
    .map(|_| main)
}

/// The paths of `git status --porcelain -z` output: a field of fewer than 4 characters is skipped, and the
/// field after a rename or a copy, the original path, is skipped with it.
fn porcelain_paths(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut fields = text.split('\0');
    while let Some(field) = fields.next() {
        if field.chars().count() < 4 {
            continue;
        }
        paths.push(field.chars().skip(3).collect());
        if field
            .chars()
            .take(2)
            .any(|status| matches!(status, 'R' | 'C'))
        {
            fields.next();
        }
    }
    paths
}

/// The stdout of `git -C <dir> <args>` run from `cwd`, read as UTF-8 with U+FFFD for invalid bytes; `None`
/// when git answered no: a non-zero exit, silently, or a git that could not be started, as one Debug record.
/// A leading `--no-optional-locks` in `args` goes before `-C`.
fn git_read(
    ports: &Ports<'_>,
    diagnostics: &mut Diagnostics<'_>,
    cwd: &Path,
    dir: &Path,
    args: &[&str],
) -> Option<String> {
    let (locks, rest) = match args.split_first() {
        Some((first, rest)) if *first == "--no-optional-locks" => (Some(*first), rest),
        _ => (None, args),
    };
    let mut full: Vec<&OsStr> = locks.map(OsStr::new).into_iter().collect();
    full.push(OsStr::new("-C"));
    full.push(dir.as_os_str());
    full.extend(rest.iter().map(OsStr::new));
    match git::run(ports.programs, cwd, &full) {
        Ok(finished) => (finished.exit == Exit::Code(0))
            .then(|| String::from_utf8_lossy(&finished.stdout).into_owned()),
        Err(failure) => {
            if let git::GitFailure::Internal(error) = failure {
                debug(
                    diagnostics,
                    &format!(
                        "git {} failed in {}: {error}",
                        rest.join(" "),
                        dir.display()
                    ),
                );
            }
            None
        }
    }
}

fn debug(diagnostics: &mut Diagnostics<'_>, message: &str) {
    diagnostics::record(
        diagnostics.err,
        diagnostics.log,
        &Record {
            level: Level::Debug,
            origin: ORIGIN,
            message,
            only_when_switched: false,
        },
    );
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io;
    use std::sync::Mutex;

    use super::*;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::programs::{Call, Finished, RunPrograms};
    use crate::trace::{CommandTracer, TraceLog};

    const CONFIG: &str = "/ws/.winter/config.toml";

    /// A program port that keeps each call's arguments and answers as the test says.
    struct Scripted<A> {
        calls: Mutex<Vec<Vec<String>>>,
        answer: A,
    }

    impl<A: Fn(&[String]) -> io::Result<Finished>> Scripted<A> {
        fn new(answer: A) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                answer,
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().expect("calls lock").clone()
        }
    }

    impl<A: Fn(&[String]) -> io::Result<Finished> + Sync> RunPrograms for Scripted<A> {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let args: Vec<String> = call
                .args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            self.calls.lock().expect("calls lock").push(args.clone());
            (self.answer)(&args)
        }
    }

    fn ended(code: i32, stdout: &[u8]) -> io::Result<Finished> {
        Ok(Finished {
            exit: Exit::Code(code),
            stdout: stdout.to_vec(),
            stderr: Vec::new(),
        })
    }

    /// A tracer that keeps each attribute set.
    #[derive(Default)]
    struct Recording(Mutex<Vec<(String, String)>>);

    impl CommandTracer for Recording {
        fn command_started(&self, _: &[String], _: TraceLog) {}

        fn set_command_attribute(&self, key: &'static str, value: &str) {
            self.0
                .lock()
                .expect("attributes lock")
                .push((key.to_owned(), value.to_owned()));
        }
    }

    fn debug_log() -> Log {
        Log {
            threshold: Level::Debug,
            switched: false,
        }
    }

    fn env_with(value: Option<&str>) -> ProcessEnv {
        ProcessEnv::from_vars(
            value.map(|value| (OsString::from(INVOCATION_CWD), OsString::from(value))),
        )
    }

    #[test]
    fn the_invocation_directory_is_a_set_value_as_given_and_else_the_working_directory() {
        let cwd = Path::new("/ws/here");
        for given in ["/elsewhere", "relative/dir"] {
            assert_eq!(
                invocation_cwd(&env_with(Some(given)), cwd),
                Path::new(given)
            );
        }
        for unset in [Some(""), None] {
            assert_eq!(invocation_cwd(&env_with(unset), cwd), cwd);
        }
    }

    /// Two environments, `alpha` and `beta`, of one project, under `/ws`.
    fn two_environments(config: &[u8]) -> MemoryFiles {
        MemoryFiles::default()
            .with(CONFIG, config)
            .dir("/ws/alpha/api")
            .dir("/ws/beta/api")
    }

    const TWO: &[u8] =
        b"env_aliases = [\"alpha\", \"beta\"]\n\n[[project_repository]]\nname = \"api\"\n";

    /// The attributes `report_env` set for `names` and what it wrote to stderr.
    fn reported(files: &MemoryFiles, names: &[&str]) -> (Vec<(String, String)>, String) {
        let tracer = Recording::default();
        let programs = Scripted::new(|args: &[String]| panic!("git was started: {args:?}"));
        let ports = Ports {
            files,
            writer: &crate::files::OsFiles,
            programs: &programs,
            tracer: &tracer,
        };
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: debug_log(),
        };
        let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
        report_env(&ports, &mut diagnostics, Path::new("/ws"), &names);
        let set = tracer.0.lock().expect("attributes lock").clone();
        (set, String::from_utf8(err).expect("UTF-8"))
    }

    #[test]
    fn exactly_one_matching_environment_is_reported() {
        let files = two_environments(TWO);

        let (set, err) = reported(&files, &["alpha/x"]);

        assert_eq!(set, [(ENV_ATTRIBUTE.to_owned(), "alpha".to_owned())]);
        assert_eq!(err, "");
    }

    #[test]
    fn an_ambiguous_unknown_or_workspace_segment_reports_nothing() {
        let files = two_environments(TWO);

        for names in [&["*"][..], &["ghost"], &["workspace/x"], &[""], &[]] {
            assert_eq!(
                reported(&files, names),
                (Vec::new(), String::new()),
                "{names:?}"
            );
        }
    }

    #[test]
    fn a_configuration_that_does_not_parse_is_one_debug_record() {
        let files = two_environments(b"env_aliases = [");

        let (set, err) = reported(&files, &["alpha"]);

        assert_eq!(set, []);
        assert_eq!(
            err.matches("could not report the command's target env: ")
                .count(),
            1,
            "{err:?}"
        );
        assert!(
            err.starts_with("could not report the command's target env: "),
            "{err:?}"
        );
    }

    #[test]
    fn the_status_read_takes_no_lock_and_skips_what_the_porcelain_form_says() {
        let porcelain = "R  new.md\0old.md\0?? a.md\0C  copy.md\0orig.md\0 M\0x\0 M kept.md\0";
        let programs = Scripted::new(|args: &[String]| match args.last().map(String::as_str) {
            Some("--show-toplevel") => ended(0, b"/repo\n"),
            Some("-z") if args.contains(&"status".to_owned()) => ended(0, porcelain.as_bytes()),
            _ => ended(1, b""),
        });

        let (paths, err) = changed_paths(&programs);

        assert_eq!(paths, ["new.md", "a.md", "copy.md", "kept.md"]);
        assert_eq!(err, "");
        assert!(
            programs.calls().contains(
                &[
                    "--no-optional-locks",
                    "-C",
                    "/repo",
                    "status",
                    "--porcelain",
                    "-z"
                ]
                .map(str::to_owned)
                .to_vec()
            ),
            "{:?}",
            programs.calls()
        );
    }

    #[test]
    fn a_status_that_cannot_be_started_leaves_the_unpushed_paths_and_one_debug_record() {
        let programs = Scripted::new(|args: &[String]| {
            if args.contains(&"status".to_owned()) {
                return Err(io::Error::other("no git here"));
            }
            match args.last().map(String::as_str) {
                Some("--show-toplevel") => ended(0, b"/repo\n"),
                Some("@{u}") => ended(0, b"origin/main\n"),
                Some("origin/main..HEAD") => ended(0, b"pushed.md\0"),
                _ => ended(1, b""),
            }
        });

        let (paths, err) = changed_paths(&programs);

        assert_eq!(paths, ["pushed.md"]);
        assert_eq!(
            err,
            "git status --porcelain -z failed in /repo: no git here\n"
        );
    }

    /// The paths below `/repo` `--changed` resolves to under `programs`, and what it wrote to stderr.
    fn changed_paths(programs: &dyn RunPrograms) -> (Vec<String>, String) {
        let files = MemoryFiles::default().with(CONFIG, TWO);
        let workspace = crate::config_load::load(&files, Path::new("/ws")).expect("a workspace");
        let tracer = Recording::default();
        let ports = Ports {
            files: &files,
            writer: &crate::files::OsFiles,
            programs,
            tracer: &tracer,
        };
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: debug_log(),
        };
        let resolved = changed(
            &ports,
            &mut diagnostics,
            &workspace,
            Path::new("/ws"),
            Path::new("/repo/sub"),
        )
        .expect("a scope");
        let paths = resolved
            .scope
            .paths
            .iter()
            .map(|path| {
                path.strip_prefix("/repo")
                    .expect("under top")
                    .display()
                    .to_string()
            })
            .collect();
        (paths, String::from_utf8(err).expect("UTF-8"))
    }
}
