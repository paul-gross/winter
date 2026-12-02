//! The scope and runtime environments of a service, the preflight of a launch, and the launch line.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::declarations::{Declarations, ServiceDecl, Violation, launch_violations};
use super::processes::base_environment;
use crate::process::Interrupts;
use crate::programs::{Call, Exit, Group, find_program};
use crate::scope_env::{LaunchEnvironment, WORKSPACE_SCOPE, quote};
use crate::services::declarations::{DeclScope, launch_directory, reference_name};
use crate::services::provider::{Invocation, ProviderFailure, helper_call};

/// The program name the shell of a source runs under, which its script reads its arguments after.
const SOURCE_NAME: &str = "winter-service-tmux-env";

/// The script of the scope source: the scope's variables evaluated in the shell, whose environment is printed.
const SCOPE_SCRIPT: &str =
    "set -eu; scope_output=$(winter env \"$1\" ${2:+\"$2\"}) || exit $?; eval \"$scope_output\"; ";

/// The script of the env-file source: the file sourced with every assignment exported.
const ENV_FILE_SCRIPT: &str =
    "set -a; . \"$1\"; status=$?; set +a; [ \"$status\" -eq 0 ] || exit \"$status\"; ";

/// Where the program `env` is looked for, in order, as `os.defpath` gives them.
const ENV_PATH: &str = "/bin:/usr/bin";

/// The action whose scope environment `S` is wanted.
#[derive(Debug, Clone, Copy)]
pub enum LaunchAction<'a> {
    /// `S` is the environment of the call.
    Up(&'a LaunchEnvironment),
    /// `S` is the observing environment of the call, with command entries masked.
    Down(&'a LaunchEnvironment),
    /// `S` is the observing environment of the call, with command entries masked.
    Status(&'a LaunchEnvironment),
    /// `S` is the output of the scope source with `--resolve`, run once, and only when a selected service has
    /// an `[env]` mapping.
    Restart,
    /// `S` is empty.
    Logs,
}

/// One service's launch line, ready to send to its pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchLine {
    pub service: String,
    pub line: String,
}

/// The scope environment `S` of `action` for the `services` selected in `scope`.
///
/// # Errors
///
/// A [`ProviderFailure`] naming the scope when the scope source of a restart cannot run or fails.
pub fn scope_environment(
    call: &Invocation<'_, '_>,
    scope: &str,
    action: LaunchAction<'_>,
    services: &[&ServiceDecl],
) -> Result<Vec<(String, String)>, ProviderFailure> {
    match action {
        LaunchAction::Up(launch) | LaunchAction::Down(launch) | LaunchAction::Status(launch) => {
            Ok(launch.env.clone())
        }
        LaunchAction::Logs => Ok(Vec::new()),
        LaunchAction::Restart => {
            if services.iter().all(|service| service.env.is_empty()) {
                return Ok(Vec::new());
            }
            let what = format!("evaluate the environment of scope {scope}");
            let arguments = [OsStr::new(scope), OsStr::new("--resolve")];
            let source = Source {
                script: SCOPE_SCRIPT,
                arguments: &arguments,
                cwd: &scope_root(call.root, scope),
                input: &[],
                interrupts: None,
            };
            run_source(call, scope, &what, &source)
        }
    }
}

/// The runtime environment `R` of one `service` of `scope`: `s` laid over the base environment, then, when
/// `env_file` is declared, the output of the env-file source run at the launch directory of the service.
///
/// With `interrupts`, the source runs in [`Group::Shared`] and defers an interrupt until it is reaped; the caller
/// then reads [`Interrupts::pending`].
///
/// # Errors
///
/// A [`ProviderFailure`] naming the scope when the env file is absent or its source fails.
pub fn runtime_environment(
    call: &Invocation<'_, '_>,
    scope: &str,
    service: &ServiceDecl,
    env_file: Option<&str>,
    s: &[(String, String)],
    interrupts: Option<&Interrupts>,
) -> Result<BTreeMap<OsString, OsString>, ProviderFailure> {
    let mut runtime = base_environment(call.snapshot);
    for (key, value) in s {
        runtime.insert(key.into(), value.into());
    }
    let Some(env_file) = env_file else {
        return Ok(runtime);
    };
    let file = scope_root(call.root, scope).join(env_file);
    if !call.host.is_file(&file) {
        return Err(failure(
            scope,
            format!("could not source {}: file does not exist", file.display()),
        ));
    }
    let directory = service_directory(call.root, scope, service);
    let what = format!("source {}", file.display());
    let source = Source {
        script: ENV_FILE_SCRIPT,
        arguments: &[file.as_os_str()],
        cwd: &directory,
        input: s,
        interrupts,
    };
    let sourced = run_source(call, scope, &what, &source)?;
    for (key, value) in sourced {
        runtime.insert(key.into(), value.into());
    }
    Ok(runtime)
}

/// The preflight of a launch or restart, over the selected `services` of `scope` in launch order, with the
/// scope environment `s`: the five steps for each service, in order, and the launch lines when none refuses.
///
/// Starts no program but the sources of the resolution step, and changes nothing.
///
/// # Errors
///
/// The first [`ProviderFailure`], which names the scope and the service.
pub fn preflight(
    call: &Invocation<'_, '_>,
    decls: &Declarations,
    scope: &str,
    services: &[&ServiceDecl],
    s: &[(String, String)],
) -> Result<Vec<LaunchLine>, ProviderFailure> {
    let kind = if scope == WORKSPACE_SCOPE {
        DeclScope::Workspace
    } else {
        DeclScope::Project
    };
    let root = scope_root(call.root, scope);
    let mut lines = Vec::new();
    for service in services {
        if let Some(violation) = launch_violations(kind, service).first() {
            return Err(failure(scope, refusal(violation)));
        }
        if sources(scope, service)
            && let Some(env_file) = &decls.env_file
        {
            let file = root.join(env_file);
            if !call.host.is_file(&file) {
                return Err(failure(
                    scope,
                    format!(
                        "service '{}': env file {} does not exist",
                        service.name,
                        file.display()
                    ),
                ));
            }
        }
        if !service.env.is_empty() {
            let runtime =
                runtime_environment(call, scope, service, decls.env_file.as_deref(), s, None)?;
            resolve_mapping(scope, service, &runtime)?;
        }
        lines.push(LaunchLine {
            service: service.name.clone(),
            line: launch_line(call.host.executable(), call.root, scope, decls, service),
        });
    }
    Ok(lines)
}

/// The text sent to the pane of `service` of `scope`, whose shell runs it.
#[must_use]
pub fn launch_line(
    executable: &Path,
    root: &Path,
    scope: &str,
    decls: &Declarations,
    service: &ServiceDecl,
) -> String {
    let scope_root = scope_root(root, scope);
    let directory = service_directory(root, scope, service);
    let mut line = format!("cd {}", quote_path(&directory));
    if sources(scope, service) {
        line.push_str(&format!(
            " && __winter_env=\"$(winter env {} --resolve)\" && eval \"$__winter_env\"",
            quote(scope)
        ));
        if let Some(env_file) = &decls.env_file {
            let file = quote_path(&scope_root.join(env_file));
            if service.env.is_empty() {
                line.push_str(&format!(" && . {file}"));
            } else {
                line.push_str(&format!(" && set -a && . {file} && set +a"));
            }
        }
    }
    for (key, value) in &service.env {
        line.push_str(&format!(" && export {}={}", quote(key), value_text(value)));
    }
    line.push_str(&format!(
        " && echo {}",
        quote(&format!("=== {} ===", service.name))
    ));
    if service.cmd.is_empty() {
        return line;
    }
    if service.captured() {
        let log = scope_root
            .join(".winter")
            .join("logs")
            .join(format!("{}.log", service.name));
        line.push_str(&format!(
            " && {{ {} ; }} 2>&1 | OTEL_SDK_DISABLED=true {} service tmux-log-writer {} --rotate-size {} --max-rotations {}",
            service.cmd,
            quote_path(executable),
            quote_path(&log),
            decls.logs.rotate_size_bytes,
            decls.logs.max_rotations,
        ));
    } else {
        line.push_str(&format!(" && {}", service.cmd));
    }
    line
}

/// Whether the line of `service` sources the scope and the env file: a feature scope always, the workspace
/// scope only for a service with an `[env]` mapping.
pub(super) fn sources(scope: &str, service: &ServiceDecl) -> bool {
    scope != WORKSPACE_SCOPE || !service.env.is_empty()
}

pub(super) fn scope_root(root: &Path, scope: &str) -> PathBuf {
    if scope == WORKSPACE_SCOPE {
        root.to_path_buf()
    } else {
        root.join(scope)
    }
}

pub(super) fn service_directory(root: &Path, scope: &str, service: &ServiceDecl) -> PathBuf {
    let env = (scope != WORKSPACE_SCOPE).then_some(scope);
    launch_directory(root, env, service.cwd.as_deref())
}

fn quote_path(path: &Path) -> String {
    quote(&path.to_string_lossy())
}

fn failure(scope: &str, message: String) -> ProviderFailure {
    ProviderFailure {
        exit: 1,
        message: format!("{scope}: {message}"),
    }
}

/// The refusal a violation of the launch makes, naming the service.
fn refusal(violation: &Violation) -> String {
    match violation {
        Violation::CwdAbsolute { name, value, .. } => {
            format!(
                "service '{name}': cwd '{value}' is absolute; it must be relative to the scope root"
            )
        }
        Violation::CwdOutside { name, value, .. } => {
            format!("service '{name}': cwd '{value}' leaves the scope root")
        }
        Violation::EnvKey { name, key, .. } => {
            format!("service '{name}': env key '{key}' is not a variable name")
        }
        Violation::EnvNul { name, key, .. } => {
            format!("service '{name}': env.{key} holds a NUL byte")
        }
        Violation::EnvReference {
            name,
            key,
            reference,
            ..
        } => format!("service '{name}': env.{key} holds a malformed reference '{reference}'"),
        _ => unreachable!("`launch_violations` yields only cwd and env faults"),
    }
}

/// One run of a declared value: text, or a `${NAME}` reference.
pub(super) enum Part<'v> {
    Text(&'v str),
    Reference(&'v str),
}

/// `value` as its runs of text and references, in order.
pub(super) fn parts(value: &str) -> Vec<Part<'_>> {
    let mut found = Vec::new();
    let mut rest = value;
    let mut text_from = 0;
    let mut at = 0;
    while let Some(offset) = value[at..].find("${") {
        let start = at + offset;
        if let Some(name) = reference_name(&value[start + 2..]) {
            if text_from < start {
                found.push(Part::Text(&value[text_from..start]));
            }
            found.push(Part::Reference(name));
            at = start + 2 + name.len() + 1;
            text_from = at;
        } else {
            at = start + 2;
        }
    }
    rest = &rest[text_from..];
    if !rest.is_empty() {
        found.push(Part::Text(rest));
    }
    found
}

/// The text a launch line exports for the declared `value`: each reference as `"${NAME}"`, the rest quoted.
fn value_text(value: &str) -> String {
    if value.is_empty() {
        return quote(value);
    }
    parts(value)
        .into_iter()
        .map(|part| match part {
            Part::Text(text) => quote(text),
            Part::Reference(name) => format!("\"${{{name}}}\""),
        })
        .collect()
}

/// Resolves each `[env]` entry of `service` in order against `runtime` and the entries before it, and returns
/// the resolved entries in order; fails naming every reference that has no value.
///
/// # Errors
///
/// A [`ProviderFailure`] naming the scope and the service when a reference has no value.
pub(super) fn resolve_mapping(
    scope: &str,
    service: &ServiceDecl,
    runtime: &BTreeMap<OsString, OsString>,
) -> Result<Vec<(String, String)>, ProviderFailure> {
    let mut resolved: Vec<(String, String)> = Vec::new();
    let mut missing = Vec::new();
    for (key, value) in &service.env {
        let mut text = String::new();
        let mut complete = true;
        for part in parts(value) {
            match part {
                Part::Text(piece) => text.push_str(piece),
                Part::Reference(name) => {
                    let held = resolved
                        .iter()
                        .rev()
                        .find(|(held, _)| held == name)
                        .map(|(_, value)| value.clone())
                        .or_else(|| {
                            runtime
                                .get(OsStr::new(name))
                                .map(|value| value.to_string_lossy().into_owned())
                        });
                    match held {
                        Some(held) => text.push_str(&held),
                        None => {
                            complete = false;
                            missing.push(format!("env.{key} -> ${{{name}}}"));
                        }
                    }
                }
            }
        }
        if complete {
            resolved.push((key.clone(), text));
        }
    }
    if missing.is_empty() {
        return Ok(resolved);
    }
    Err(failure(
        scope,
        format!(
            "service '{}': unresolved references: {}",
            service.name,
            missing.join(", ")
        ),
    ))
}

/// One run of a source script.
struct Source<'a> {
    script: &'a str,
    arguments: &'a [&'a OsStr],
    cwd: &'a Path,
    /// Laid over the base environment.
    input: &'a [(String, String)],
    interrupts: Option<&'a Interrupts>,
}

/// Runs a source script in its directory and returns the environment it prints.
fn run_source(
    call: &Invocation<'_, '_>,
    scope: &str,
    what: &str,
    source: &Source<'_>,
) -> Result<Vec<(String, String)>, ProviderFailure> {
    let Source {
        script,
        arguments,
        cwd,
        input,
        interrupts,
    } = *source;
    let Some(env) = find_program("env", Some(OsStr::new(ENV_PATH)), Path::new("/"), &|path| {
        call.host.is_executable(path)
    }) else {
        return Err(failure(
            scope,
            format!("could not {what}: no env program in /bin or /usr/bin"),
        ));
    };
    let command = format!("{script}{} -0", quote_path(&env));
    let mut words: Vec<&OsStr> = vec![
        OsStr::new("/bin/sh"),
        OsStr::new("-c"),
        OsStr::new(&command),
        OsStr::new(SOURCE_NAME),
    ];
    words.extend_from_slice(arguments);
    let overlay: Vec<(&OsStr, &OsStr)> = input
        .iter()
        .map(|(key, value)| (OsStr::new(key), OsStr::new(value)))
        .collect();
    let mut started = Call {
        env: &overlay,
        ..helper_call(&words, cwd)
    };
    if let Some(interrupts) = interrupts {
        started.group = Group::Shared;
        started.interrupts = Some(interrupts);
    }
    let finished = call
        .programs
        .run(&started)
        .map_err(|error| failure(scope, format!("could not {what}: {error}")))?;
    if finished.exit != Exit::Code(0) {
        return Err(failure(
            scope,
            format!(
                "could not {what} (exit {}): {}",
                finished.exit.number(),
                String::from_utf8_lossy(&finished.stderr).trim()
            ),
        ));
    }
    parse_environment(&finished.stdout)
        .map_err(|cause| failure(scope, format!("could not {what}: {cause}")))
}

/// The assignments of the NUL-separated output of `env -0`.
fn parse_environment(output: &[u8]) -> Result<Vec<(String, String)>, String> {
    let mut items: Vec<&[u8]> = output.split(|byte| *byte == 0).collect();
    if items.last().is_some_and(|last| last.is_empty()) {
        items.pop();
    }
    items
        .into_iter()
        .map(|item| {
            let text =
                std::str::from_utf8(item).map_err(|_| "its environment is not UTF-8".to_owned())?;
            text.split_once('=')
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .ok_or_else(|| format!("its environment holds an item without `=`: {text:?}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io;
    use std::sync::Mutex;

    use super::*;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::{Finished, RunPrograms, Stdin};
    use crate::services::host::{MemoryHost, ProviderHost};
    use crate::services::tmux::declarations::{LogConfig, LogMode, PaneTarget};

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Started {
        args: Vec<String>,
        cwd: PathBuf,
        env: Vec<(String, String)>,
        remove: Vec<String>,
        stdin: Stdin,
        group: Group,
        deferring: bool,
    }

    /// A program port that records each call and gives it the next scripted answer.
    #[derive(Default)]
    struct Recording {
        started: Mutex<Vec<Started>>,
        answers: Mutex<VecDeque<io::Result<Finished>>>,
    }

    impl Recording {
        fn answering(answers: Vec<io::Result<Finished>>) -> Self {
            Self {
                started: Mutex::default(),
                answers: Mutex::new(answers.into()),
            }
        }

        fn started(&self) -> Vec<Started> {
            self.started.lock().expect("started").clone()
        }
    }

    impl RunPrograms for Recording {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let text = |word: &OsStr| word.to_string_lossy().into_owned();
            self.started.lock().expect("started").push(Started {
                args: call.args.iter().map(|word| text(word)).collect(),
                cwd: call.cwd.to_owned(),
                env: call
                    .env
                    .iter()
                    .map(|(key, value)| (text(key), text(value)))
                    .collect(),
                remove: call.remove.iter().map(|word| text(word)).collect(),
                stdin: call.stdin,
                group: call.group,
                deferring: call.interrupts.is_some(),
            });
            self.answers
                .lock()
                .expect("answers")
                .pop_front()
                .expect("a scripted answer")
        }
    }

    fn printed(items: &[&str]) -> io::Result<Finished> {
        let mut stdout = Vec::new();
        for item in items {
            stdout.extend_from_slice(item.as_bytes());
            stdout.push(0);
        }
        Ok(Finished {
            exit: Exit::Code(0),
            stdout,
            stderr: Vec::new(),
        })
    }

    fn exited(code: i32, stderr: &str) -> io::Result<Finished> {
        Ok(Finished {
            exit: Exit::Code(code),
            stdout: Vec::new(),
            stderr: stderr.into(),
        })
    }

    fn service(name: &str, cmd: &str) -> ServiceDecl {
        ServiceDecl {
            name: name.to_owned(),
            target: PaneTarget { window: 0, pane: 0 },
            cmd: cmd.to_owned(),
            log: LogMode::File,
            health: None,
            startup: None,
            port: None,
            cwd: None,
            depends_on: Vec::new(),
            env: Vec::new(),
        }
    }

    fn mapped(mut service: ServiceDecl, env: &[(&str, &str)]) -> ServiceDecl {
        service.env = env
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        service
    }

    fn declarations(env_file: Option<&str>) -> Declarations {
        Declarations {
            session_prefix: None,
            env_file: env_file.map(str::to_owned),
            layout_hook: None,
            workspace_layout_hook: None,
            logs: LogConfig {
                rotate_size_bytes: 1000,
                max_rotations: 3,
                retention_seconds: 60,
            },
            services: Vec::new(),
            workspace_services: Vec::new(),
        }
    }

    fn host() -> MemoryHost {
        let host = MemoryHost::default();
        host.create_dir_all(Path::new("/ws/alpha"), 0o755)
            .expect("directory");
        host.state
            .lock()
            .expect("state")
            .executable
            .insert("/bin/env".into());
        host
    }

    /// Runs `act` with an invocation over `host` and `programs`, and what it wrote.
    fn calling<T>(
        host: &MemoryHost,
        programs: &Recording,
        act: impl FnOnce(&Invocation<'_, '_>) -> T,
    ) -> T {
        let files = MemoryFiles::default();
        let snapshot = ProcessEnv::from_vars([]);
        let interrupts = Interrupts::new();
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let call = Invocation {
            root: Path::new("/ws"),
            service_prefix: "acme",
            ports_per_env: 10,
            snapshot: &snapshot,
            files: &files,
            host,
            programs,
            interrupts: &interrupts,
            diagnostics: &mut diagnostics,
        };
        act(&call)
    }

    fn message<T: std::fmt::Debug>(answer: Result<T, ProviderFailure>) -> String {
        let failure = answer.expect_err("a failure");
        assert_eq!(failure.exit, 1);
        failure.message
    }

    #[test]
    fn the_scope_source_of_a_restart_runs_with_resolve_and_its_output_is_s() {
        let host = host();
        let programs = Recording::answering(vec![printed(&["A=1", "B=x=y"])]);
        let api = mapped(service("api", "run"), &[("K", "v")]);

        let s = calling(&host, &programs, |call| {
            scope_environment(call, "alpha", LaunchAction::Restart, &[&api])
        })
        .expect("S");

        assert_eq!(
            s,
            [
                ("A".to_owned(), "1".to_owned()),
                ("B".to_owned(), "x=y".to_owned())
            ]
        );
        let [started] = programs.started().try_into().expect("one program");
        assert_eq!(started.args[..2], ["/bin/sh", "-c"]);
        assert!(
            started.args[2].ends_with("/bin/env -0"),
            "{:?}",
            started.args
        );
        assert_eq!(
            started.args[3..],
            ["winter-service-tmux-env", "alpha", "--resolve"]
        );
        assert_eq!(started.cwd, Path::new("/ws/alpha"));
        assert_eq!(started.stdin, Stdin::Null);
        assert!(started.env.is_empty());
        assert!(started.remove.contains(&"WINTER_ENV".to_owned()));
    }

    #[test]
    fn a_restart_without_a_mapping_starts_no_program_and_logs_have_none() {
        let host = host();
        let programs = Recording::default();
        let api = service("api", "run");

        let (restart, logs) = calling(&host, &programs, |call| {
            (
                scope_environment(call, "alpha", LaunchAction::Restart, &[&api]),
                scope_environment(call, "alpha", LaunchAction::Logs, &[&api]),
            )
        });

        assert_eq!(restart.expect("S"), []);
        assert_eq!(logs.expect("S"), []);
        assert!(programs.started().is_empty());
    }

    #[test]
    fn up_down_and_status_take_the_environment_of_the_call() {
        let host = host();
        let programs = Recording::default();
        let launch = LaunchEnvironment {
            remove: Vec::new(),
            env: vec![("WINTER_ENV".to_owned(), "alpha".to_owned())],
        };
        let api = service("api", "run");

        calling(&host, &programs, |call| {
            for action in [
                LaunchAction::Up(&launch),
                LaunchAction::Down(&launch),
                LaunchAction::Status(&launch),
            ] {
                let s = scope_environment(call, "alpha", action, &[&api]).expect("S");
                assert_eq!(s, launch.env);
            }
        });
        assert!(programs.started().is_empty());
    }

    #[test]
    fn a_scope_source_failure_names_the_exit_and_the_trimmed_stderr() {
        let host = host();
        let programs = Recording::answering(vec![exited(3, "  no such scope\n")]);
        let api = mapped(service("api", "run"), &[("K", "v")]);

        let text = message(calling(&host, &programs, |call| {
            scope_environment(call, "alpha", LaunchAction::Restart, &[&api])
        }));

        assert!(text.contains("alpha"), "{text}");
        assert!(text.contains("(exit 3): no such scope"), "{text}");
        assert!(!text.ends_with('\n'), "{text}");
    }

    #[test]
    fn an_item_without_an_equals_sign_or_not_utf8_fails() {
        let host = host();
        let api = mapped(service("api", "run"), &[("K", "v")]);
        let bad = Finished {
            exit: Exit::Code(0),
            stdout: b"A=\xff\0".to_vec(),
            stderr: Vec::new(),
        };
        for answer in [printed(&["A=1", "broken"]), Ok(bad)] {
            let programs = Recording::answering(vec![answer]);

            let text = message(calling(&host, &programs, |call| {
                scope_environment(call, "alpha", LaunchAction::Restart, &[&api])
            }));

            assert!(text.contains("alpha"), "{text}");
        }
    }

    #[test]
    fn an_absent_env_file_fails_naming_it_and_starts_no_program() {
        let host = host();
        let programs = Recording::default();
        let api = service("api", "run");

        let text = message(calling(&host, &programs, |call| {
            runtime_environment(call, "alpha", &api, Some(".env"), &[], None)
        }));

        assert!(
            text.contains("could not source /ws/alpha/.env: file does not exist"),
            "{text}"
        );
        assert!(programs.started().is_empty());
    }

    #[test]
    fn the_env_file_source_runs_at_the_launch_directory_over_s() {
        let host = host();
        host.replace(Path::new("/ws/alpha/.env"), b"X=1\n")
            .expect("file");
        let programs = Recording::answering(vec![printed(&["WINTER_ENV=alpha", "X=1"])]);
        let mut api = service("api", "run");
        api.cwd = Some("api".to_owned());
        let s = vec![("WINTER_ENV".to_owned(), "alpha".to_owned())];

        let runtime = calling(&host, &programs, |call| {
            runtime_environment(call, "alpha", &api, Some(".env"), &s, None)
        })
        .expect("R");

        assert_eq!(runtime.get(OsStr::new("X")), Some(&OsString::from("1")));
        let [started] = programs.started().try_into().expect("one program");
        assert_eq!(started.cwd, Path::new("/ws/alpha/api"));
        assert_eq!(
            started.args[3..],
            ["winter-service-tmux-env", "/ws/alpha/.env"]
        );
        assert_eq!(started.env, s);
    }

    #[test]
    fn the_env_file_source_is_shared_and_defers_only_with_interrupts() {
        let host = host();
        host.replace(Path::new("/ws/alpha/.env"), b"X=1\n")
            .expect("file");
        let programs = Recording::answering(vec![printed(&["X=1"]), printed(&["X=1"])]);
        let api = service("api", "run");
        let interrupts = Interrupts::new();

        calling(&host, &programs, |call| {
            runtime_environment(call, "alpha", &api, Some(".env"), &[], None)
        })
        .expect("preflight R");
        calling(&host, &programs, |call| {
            runtime_environment(call, "alpha", &api, Some(".env"), &[], Some(&interrupts))
        })
        .expect("status R");

        let started = programs.started();
        assert_eq!(
            (started[0].group, started[0].deferring),
            (Group::Inherit, false)
        );
        assert_eq!(
            (started[1].group, started[1].deferring),
            (Group::Shared, true)
        );
    }

    #[test]
    fn the_mapping_resolves_in_order_and_a_later_entry_sees_an_earlier_one() {
        let api = mapped(
            service("api", "run"),
            &[("A", "${BASE}-a"), ("B", "${A}/b"), ("C", "plain")],
        );
        let runtime: BTreeMap<OsString, OsString> =
            [("BASE".into(), "root".into())].into_iter().collect();

        let resolved = resolve_mapping("alpha", &api, &runtime).expect("resolved");

        assert_eq!(
            resolved,
            [
                ("A".to_owned(), "root-a".to_owned()),
                ("B".to_owned(), "root-a/b".to_owned()),
                ("C".to_owned(), "plain".to_owned()),
            ]
        );
    }

    #[test]
    fn preflight_refuses_a_cwd_outside_the_scope_naming_the_service() {
        let host = host();
        let programs = Recording::default();
        let mut api = service("api", "run");
        api.cwd = Some("../x".to_owned());

        let text = message(calling(&host, &programs, |call| {
            preflight(call, &declarations(None), "alpha", &[&api], &[])
        }));

        assert!(
            text.contains("alpha") && text.contains("'api'") && text.contains("../x"),
            "{text}"
        );
    }

    #[test]
    fn preflight_refuses_a_bad_env_key_naming_service_and_key() {
        let host = host();
        let programs = Recording::default();
        let api = mapped(service("api", "run"), &[("A-B", "1")]);

        let text = message(calling(&host, &programs, |call| {
            preflight(call, &declarations(None), "alpha", &[&api], &[])
        }));

        assert!(text.contains("'api'") && text.contains("A-B"), "{text}");
        assert!(programs.started().is_empty());
    }

    #[test]
    fn preflight_refuses_a_missing_env_file_the_line_sources() {
        let host = host();
        let programs = Recording::default();
        let api = service("api", "run");

        let text = message(calling(&host, &programs, |call| {
            preflight(call, &declarations(Some(".env")), "alpha", &[&api], &[])
        }));

        assert!(text.contains("/ws/alpha/.env"), "{text}");
        assert!(programs.started().is_empty());
    }

    #[test]
    fn an_unmapped_workspace_service_needs_no_env_file() {
        let host = host();
        let programs = Recording::default();
        let api = service("api", "run");

        let lines = calling(&host, &programs, |call| {
            preflight(call, &declarations(Some(".env")), "workspace", &[&api], &[])
        })
        .expect("launches");

        assert_eq!(lines.len(), 1);
        assert!(programs.started().is_empty());
    }

    #[test]
    fn preflight_names_every_unresolved_reference() {
        let host = host();
        let programs = Recording::default();
        let api = mapped(
            service("api", "run"),
            &[
                ("A", "${ONE}"),
                ("B", "${TWO}x"),
                ("C", "${A}"),
                ("D", "${HOME_NOT}"),
            ],
        );
        let s = vec![("ONE".to_owned(), "1".to_owned())];

        let text = message(calling(&host, &programs, |call| {
            preflight(call, &declarations(None), "alpha", &[&api], &s)
        }));

        assert!(text.contains("env.B -> ${TWO}"), "{text}");
        assert!(text.contains("env.D -> ${HOME_NOT}"), "{text}");
        assert!(
            !text.contains("env.A ->") && !text.contains("env.C ->"),
            "{text}"
        );
    }

    #[test]
    fn an_entry_resolves_from_the_entries_before_it_and_the_env_file() {
        let host = host();
        host.replace(Path::new("/ws/alpha/.env"), b"")
            .expect("file");
        let programs = Recording::answering(vec![printed(&["FROM_FILE=1"])]);
        let api = mapped(
            service("api", "run"),
            &[("A", "${FROM_FILE}"), ("B", "${A}-x")],
        );

        let lines = calling(&host, &programs, |call| {
            preflight(call, &declarations(Some(".env")), "alpha", &[&api], &[])
        })
        .expect("launches");

        assert_eq!(lines.len(), 1);
        assert_eq!(programs.started().len(), 1);
    }

    #[test]
    fn an_unselected_service_with_a_bad_mapping_blocks_nothing() {
        let host = host();
        let programs = Recording::default();
        let bad = mapped(service("bad", "run"), &[("A-B", "1")]);
        let good = service("good", "run");
        let selected = [&good];
        let _ = &bad;

        let lines = calling(&host, &programs, |call| {
            preflight(call, &declarations(None), "alpha", &selected, &[])
        })
        .expect("launches");

        assert_eq!(
            lines
                .iter()
                .map(|line| line.service.as_str())
                .collect::<Vec<_>>(),
            ["good"]
        );
        assert!(programs.started().is_empty());
    }

    #[test]
    fn a_captured_feature_service_line_holds_its_parts_in_order() {
        let host = host();
        host.replace(Path::new("/ws/alpha/.env"), b"")
            .expect("file");
        let programs = Recording::answering(vec![printed(&["WINTER_ENV=alpha"])]);
        let mut api = mapped(
            service("api", "run --serve"),
            &[
                ("URL", "http://${HOST}:80"),
                ("EMPTY", ""),
                ("PLAIN", "it's"),
            ],
        );
        api.cwd = Some("api".to_owned());
        let s = vec![("HOST".to_owned(), "h".to_owned())];

        let lines = calling(&host, &programs, |call| {
            preflight(call, &declarations(Some(".env")), "alpha", &[&api], &s)
        })
        .expect("launches");

        let expected = concat!(
            "cd /ws/alpha/api",
            " && __winter_env=\"$(winter env alpha --resolve)\" && eval \"$__winter_env\"",
            " && set -a && . /ws/alpha/.env && set +a",
            " && export URL=http://\"${HOST}\":80",
            " && export EMPTY=''",
            " && export PLAIN='it'\"'\"'s'",
            " && echo '=== api ==='",
            " && { run --serve ; } 2>&1 | OTEL_SDK_DISABLED=true /opt/winter/bin/winter-workspace",
            " service tmux-log-writer /ws/alpha/.winter/logs/api.log --rotate-size 1000 --max-rotations 3",
        );
        assert_eq!(lines[0].line, expected);
    }

    #[test]
    fn the_writer_pipe_names_the_executable_of_the_host_never_the_test_executable() {
        let mut host = host();
        host.program = "/srv/build/winter-workspace".into();
        let programs = Recording::default();
        let api = service("api", "run");

        let lines = calling(&host, &programs, |call| {
            preflight(call, &declarations(None), "alpha", &[&api], &[])
        })
        .expect("launches");

        assert!(
            lines[0]
                .line
                .contains("/srv/build/winter-workspace service tmux-log-writer")
        );
        let test_executable = std::env::current_exe().expect("current exe");
        assert!(!lines[0].line.contains(&*test_executable.to_string_lossy()));
        assert_eq!(host.executable(), Path::new("/srv/build/winter-workspace"));
    }

    #[test]
    fn an_interactive_service_line_ends_at_the_banner() {
        let host = host();
        let programs = Recording::default();
        let shell = service("shell", "");

        let lines = calling(&host, &programs, |call| {
            preflight(call, &declarations(None), "alpha", &[&shell], &[])
        })
        .expect("launches");

        assert!(
            lines[0].line.ends_with(" && echo '=== shell ==='"),
            "{}",
            lines[0].line
        );
    }

    #[test]
    fn a_pane_mode_service_line_ends_with_its_command() {
        let host = host();
        let programs = Recording::default();
        let mut watch = service("watch", "tail -f x | cat");
        watch.log = LogMode::Pane;

        let lines = calling(&host, &programs, |call| {
            preflight(call, &declarations(None), "alpha", &[&watch], &[])
        })
        .expect("launches");

        assert!(
            lines[0]
                .line
                .ends_with(" && echo '=== watch ===' && tail -f x | cat"),
            "{}",
            lines[0].line
        );
    }

    #[test]
    fn an_unmapped_workspace_service_line_sources_neither_scope_nor_env_file() {
        let host = host();
        let programs = Recording::default();
        let api = service("api", "run");

        let lines = calling(&host, &programs, |call| {
            preflight(call, &declarations(Some(".env")), "workspace", &[&api], &[])
        })
        .expect("launches");

        let line = &lines[0].line;
        assert!(line.starts_with("cd /ws && echo '=== api ==='"), "{line}");
        assert!(
            !line.contains("winter env") && !line.contains(".env"),
            "{line}"
        );
    }

    #[test]
    fn an_empty_mapping_sources_the_env_file_without_set_a() {
        let host = host();
        let programs = Recording::default();
        let api = service("api", "");
        host.replace(Path::new("/ws/alpha/.env"), b"")
            .expect("file");

        let lines = calling(&host, &programs, |call| {
            preflight(call, &declarations(Some(".env")), "alpha", &[&api], &[])
        })
        .expect("launches");

        assert!(
            lines[0].line.contains(" && . /ws/alpha/.env &&"),
            "{}",
            lines[0].line
        );
        assert!(!lines[0].line.contains("set -a"), "{}", lines[0].line);
    }

    #[test]
    fn values_keep_references_and_quote_the_rest() {
        assert_eq!(value_text(""), "''");
        assert_eq!(value_text("${A}"), "\"${A}\"");
        assert_eq!(value_text("a${A}c"), "a\"${A}\"c");
        assert_eq!(value_text("x y"), "'x y'");
        assert_eq!(value_text("${1A}"), "'${1A}'");
    }
}
