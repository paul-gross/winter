//! `up` of the tmux provider: creates the session of a scope when it is absent, runs its layout hook, and sends
//! the launch line of each selected service to its pane.
//!
//! Every refusal is computed before the first mutation: the preflight of the launch and of the layout hook come
//! before the session is created.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::SOCKET;
use super::client::{Ownership, Pane, SessionName, TmuxClient, session_name};
use super::declarations::{self, Declarations, ServiceDecl};
use super::launch::{LaunchAction, LaunchLine, preflight, scope_environment, scope_root};
use super::processes::{OsProcessTable, ProcessTable, terminate};
use super::selection::{Selected, declared_in, select_target};
use crate::diagnostics;
use crate::programs::{Exit, Group, Program};
use crate::scope_env::{LaunchEnvironment, WORKSPACE_SCOPE};
use crate::services::provider::{Invocation, ProviderFailure, Target, helper_call};

/// The deadline of a dependency when the budget of `up` is zero.
const DEFAULT_DEPENDENCY_WAIT: Duration = Duration::from_secs(120);
/// The pause between two reads of a dependency's status.
const DEPENDENCY_POLL: Duration = Duration::from_secs(1);

/// What a start needs besides the declarations: the launch environment and the wait budget of a dependency.
#[derive(Clone, Copy)]
struct Launching<'l> {
    env: &'l LaunchEnvironment,
    budget: Duration,
}

/// Starts what `target` selects in its scope.
pub(super) fn up(
    call: &mut Invocation<'_, '_>,
    target: &Target,
    launch: &LaunchEnvironment,
    budget: Duration,
) -> Result<(), ProviderFailure> {
    let declarations = declarations::load(call.files, call.root, call.diagnostics)
        .map_err(|error| error.failure(call.root))?;
    let scope = target.scope.as_str();
    let declared = declared_in(&declarations, scope);
    let selected = select_target(scope, declared, target.service.as_deref(), true)?;
    let name = session_name(&declarations, call, scope)?;
    let client = TmuxClient::new(call)?;
    let services: Vec<&ServiceDecl> = match &selected {
        Selected::Whole => declared.iter().collect(),
        Selected::Names(names) => declared
            .iter()
            .filter(|decl| names.contains(&decl.name))
            .collect(),
    };
    let services = in_dependency_order(scope, services);
    let whole = matches!(selected, Selected::Whole);
    match client.ownership(&name, scope)? {
        Ownership::Foreign { workspace } => Err(refusal(format!(
            "{scope}: session {} belongs to the workspace {workspace}; nothing was changed",
            name.as_str()
        ))),
        Ownership::Unmarked => Err(refusal(format!(
            "{0}: a session of that name carries no workspace mark, so it cannot be proved this workspace's; \
             once you have confirmed it is, run `tmux -L winter kill-session -t '={0}:'` and then \
             `winter service up`, or set another `session_prefix`",
            name.as_str()
        ))),
        Ownership::Owned if whole => already_running(call, &client, &name, declared),
        Ownership::Owned => partial(
            call,
            &client,
            &name,
            &declarations,
            scope,
            &services,
            Launching {
                env: launch,
                budget,
            },
        ),
        Ownership::Absent => fresh(
            call,
            &client,
            &name,
            &declarations,
            scope,
            &services,
            Launching {
                env: launch,
                budget,
            },
        ),
    }
}

/// The one notice of a whole `up` of a running session.
fn already_running(
    call: &mut Invocation<'_, '_>,
    client: &TmuxClient<'_>,
    name: &SessionName,
    declared: &[ServiceDecl],
) -> Result<(), ProviderFailure> {
    let panes = client.panes(name)?;
    let missing: Vec<&str> = declared
        .iter()
        .filter(|decl| pane_of(&panes, decl).is_none())
        .map(|decl| decl.name.as_str())
        .collect();
    let mut note = format!("session {} is already running", name.as_str());
    if !missing.is_empty() {
        note.push_str(&format!("; no pane for {}", missing.join(", ")));
    }
    diagnostics::notice(call.diagnostics.err, &note);
    Ok(())
}

/// `up` of the selected services into a session that is running: only a service with its pane and no child
/// process there is launched.
fn partial(
    call: &mut Invocation<'_, '_>,
    client: &TmuxClient<'_>,
    name: &SessionName,
    declarations: &Declarations,
    scope: &str,
    services: &[&ServiceDecl],
    launch: Launching<'_>,
) -> Result<(), ProviderFailure> {
    let panes = client.panes(name)?;
    let table = OsProcessTable::new(call.programs, call.root);
    let mut launchable: Vec<&ServiceDecl> = Vec::new();
    for service in services {
        let Some(pane) = pane_of(&panes, service) else {
            continue;
        };
        let children = table.children(pane.pid).map_err(|error| {
            refusal(format!(
                "{scope}: service '{}': could not tell whether its pane is busy: {error}",
                service.name
            ))
        })?;
        if children.is_empty() {
            launchable.push(service);
        }
    }
    if launchable.is_empty() {
        let note = format!("nothing to start in session {}", name.as_str());
        diagnostics::notice(call.diagnostics.err, &note);
        return Ok(());
    }
    let lines = lines_of(call, declarations, scope, &launchable, launch.env)?;
    send_all(
        call,
        client,
        name,
        scope,
        &launchable,
        &lines,
        launch.budget,
    )?;
    retry_startups(call, client, name, scope, &launchable, &lines, &panes)
}

/// `up` into a session that does not exist.
fn fresh(
    call: &mut Invocation<'_, '_>,
    client: &TmuxClient<'_>,
    name: &SessionName,
    declarations: &Declarations,
    scope: &str,
    services: &[&ServiceDecl],
    launch: Launching<'_>,
) -> Result<(), ProviderFailure> {
    let lines = lines_of(call, declarations, scope, services, launch.env)?;
    let hook = hook_path(call, declarations, scope);
    if let Some(path) = &hook
        && !(call.host.is_file(path) && call.host.is_executable(path))
    {
        return Err(refusal(format!(
            "{scope}: layout hook {} is not an executable file",
            path.display()
        )));
    }
    let root = scope_root(call.root, scope);
    if declarations.logs.retention_seconds > 0 {
        prune(call, declarations, scope, &root);
    }
    client.create(name, scope, &root)?;
    if let Some(path) = &hook {
        run_hook(call, client, name, scope, &root, path, launch.env)?;
    }
    let panes = match client.panes(name) {
        Ok(panes) => panes,
        Err(failure) => return Err(teardown(client, name, failure.message)),
    };
    let absent: Vec<String> = services
        .iter()
        .filter(|service| pane_of(&panes, service).is_none())
        .map(|service| {
            format!(
                "{}@{}.{}",
                service.name, service.target.window, service.target.pane
            )
        })
        .collect();
    if !absent.is_empty() {
        let message = format!(
            "{scope}: the layout left no pane for {}; the session {} was torn down",
            absent.join(", "),
            name.as_str()
        );
        return Err(teardown(client, name, message));
    }
    send_all(call, client, name, scope, services, &lines, launch.budget)?;
    retry_startups(call, client, name, scope, services, &lines, &panes)
}

/// The launch preflight of `services`, with the scope environment of this call.
fn lines_of(
    call: &Invocation<'_, '_>,
    declarations: &Declarations,
    scope: &str,
    services: &[&ServiceDecl],
    launch: &LaunchEnvironment,
) -> Result<Vec<LaunchLine>, ProviderFailure> {
    let s = scope_environment(call, scope, LaunchAction::Up(launch), services)?;
    preflight(call, declarations, scope, services, &s)
}

/// Creates the log directory, sends each line to its pane in order, and notes the start.
fn send_all(
    call: &mut Invocation<'_, '_>,
    client: &TmuxClient<'_>,
    name: &SessionName,
    scope: &str,
    services: &[&ServiceDecl],
    lines: &[LaunchLine],
    budget: Duration,
) -> Result<(), ProviderFailure> {
    let logs = scope_root(call.root, scope).join(".winter").join("logs");
    call.host.create_dir_all(&logs, 0o777).map_err(|error| {
        refusal(format!(
            "{scope}: could not create {}: {error}; nothing was started",
            logs.display()
        ))
    })?;
    for (at, (service, line)) in services.iter().zip(lines).enumerate() {
        let waited = wait_for_dependencies(
            call,
            scope,
            service,
            budget,
            &services[..at],
            &services[at..],
        )?;
        if !waited {
            return Ok(());
        }
        let pane = format!("{}.{}", service.target.window, service.target.pane);
        client.send(name, &pane, &line.line)?;
    }
    let note = format!("started in session {}", name.as_str());
    diagnostics::notice(call.diagnostics.err, &note);
    Ok(())
}

/// The settle before the first look for a child of a pane.
const SETTLE: Duration = Duration::from_millis(500);

/// Step 11 of `up`: a launched service with retries whose pane process has no child after the settle is
/// terminated and sent its line again, up to `startup.retries` times. Every service never up fails the step
/// by name with its failure; the others keep running.
fn retry_startups(
    call: &mut Invocation<'_, '_>,
    client: &TmuxClient<'_>,
    name: &SessionName,
    scope: &str,
    services: &[&ServiceDecl],
    lines: &[LaunchLine],
    panes: &[Pane],
) -> Result<(), ProviderFailure> {
    let candidates: Vec<(&ServiceDecl, &LaunchLine, &Pane, u32, f64)> = services
        .iter()
        .zip(lines)
        .filter(|(service, _)| !service.cmd.is_empty())
        .filter_map(|(service, line)| {
            let startup = service
                .startup
                .as_ref()
                .filter(|startup| startup.retries > 0)?;
            let pane = pane_of(panes, service)?;
            let retries = u32::try_from(startup.retries).ok()?;
            Some((*service, line, pane, retries, startup.retry_delay))
        })
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    call.host.sleep(SETTLE);
    let table = OsProcessTable::new(call.programs, call.root);
    let mut failed: Vec<String> = Vec::new();
    for (service, line, pane, retries, delay) in candidates {
        if let Err(reason) = settle_service(
            call, client, name, &table, service, &line.line, pane, retries, delay,
        ) {
            failed.push(format!("{}: {reason}", service.name));
        }
    }
    if failed.is_empty() {
        return Ok(());
    }
    Err(refusal(format!(
        "{scope}: did not stay up after its startup retries: {}",
        failed.join("; ")
    )))
}

/// Retries one service until its pane process has a child; the reason when it never does.
#[allow(clippy::too_many_arguments)]
fn settle_service(
    call: &mut Invocation<'_, '_>,
    client: &TmuxClient<'_>,
    name: &SessionName,
    table: &dyn ProcessTable,
    service: &ServiceDecl,
    line: &str,
    pane: &Pane,
    retries: u32,
    delay: f64,
) -> Result<(), String> {
    let up = |table: &dyn ProcessTable| -> Result<bool, String> {
        table
            .children(pane.pid)
            .map(|children| !children.is_empty())
            .map_err(|error| format!("could not tell whether its pane is busy: {error}"))
    };
    if up(table)? {
        return Ok(());
    }
    for attempt in 1..=retries {
        let terminated = terminate(table, call.host, &[pane.pid])
            .map_err(|failure| format!("could not stop it for a retry: {failure}"))?;
        for warning in terminated.warnings() {
            diagnostics::notice(call.diagnostics.err, &warning);
        }
        let note = format!("retrying {} (attempt {attempt}/{retries})", service.name);
        diagnostics::notice(call.diagnostics.err, &note);
        let pane_at = format!("{}.{}", service.target.window, service.target.pane);
        client
            .send(name, &pane_at, line)
            .map_err(|failure| failure.message)?;
        call.host.sleep(Duration::from_secs_f64(delay));
        if up(table)? {
            return Ok(());
        }
    }
    Err(format!("no process started after {retries} retries"))
}

/// The readiness wait of each `depends_on` entry of `service`, in declared order, before its line is sent.
/// `sent` and `unsent` are the services of this `up` before and from `service`, for the failure of a missed
/// deadline. Answers `false` when an interrupt is pending, which ends `up` without another send.
fn wait_for_dependencies(
    call: &mut Invocation<'_, '_>,
    scope: &str,
    service: &ServiceDecl,
    budget: Duration,
    sent: &[&ServiceDecl],
    unsent: &[&ServiceDecl],
) -> Result<bool, ProviderFailure> {
    let allowed = if budget.is_zero() {
        DEFAULT_DEPENDENCY_WAIT
    } else {
        budget
    };
    for dependency in &service.depends_on {
        let pattern = if dependency.contains('/') {
            dependency.clone()
        } else {
            format!("{scope}/{dependency}")
        };
        diagnostics::notice(
            call.diagnostics.err,
            &format!("waiting for dependency {pattern}"),
        );
        let deadline = call.host.monotonic() + allowed;
        loop {
            let ready = poll_ready(call, &pattern)?;
            if call.interrupts.pending() {
                return Ok(false);
            }
            if ready {
                break;
            }
            if call.host.monotonic() >= deadline {
                let names = |held: &[&ServiceDecl]| -> String {
                    let names: Vec<&str> = held.iter().map(|held| held.name.as_str()).collect();
                    if names.is_empty() {
                        "none".to_owned()
                    } else {
                        names.join(", ")
                    }
                };
                return Err(refusal(format!(
                    "{scope}: service '{}' timed out waiting for dependency {pattern}; sent: {}; not sent: {}",
                    service.name,
                    names(sent),
                    names(unsent)
                )));
            }
            call.host.sleep(DEPENDENCY_POLL);
        }
    }
    Ok(true)
}

/// One `winter-workspace service status <pattern> --json` read: whether the service of `pattern` is ready. A read that
/// cannot be started is a failure; one that ends otherwise than with a status document naming the service is
/// not ready.
fn poll_ready(call: &Invocation<'_, '_>, pattern: &str) -> Result<bool, ProviderFailure> {
    let args = [
        OsStr::new("service"),
        OsStr::new("status"),
        OsStr::new(pattern),
        OsStr::new("--json"),
    ];
    let mut poll = helper_call(&args, call.root);
    poll.program = Program::Workspace;
    poll.group = Group::Shared;
    poll.interrupts = Some(call.interrupts);
    let finished = call.programs.run(&poll).map_err(|error| {
        refusal(format!(
            "could not start `winter-workspace service status {pattern} --json` to wait for dependency {pattern}: {error}"
        ))
    })?;
    if finished.exit != Exit::Code(0) {
        return Ok(false);
    }
    let Ok(document) = serde_json::from_slice::<serde_json::Value>(&finished.stdout) else {
        return Ok(false);
    };
    let (env, service) = pattern.split_once('/').unwrap_or(("", pattern));
    let field = |value: &serde_json::Value, key: &str| -> Option<String> {
        value.get(key)?.as_str().map(str::to_owned)
    };
    let found = document
        .get("envs")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|held| field(held, "env").as_deref() == Some(env))
        .filter_map(|held| held.get("services")?.as_array())
        .flatten()
        .find(|held| field(held, "name").as_deref() == Some(service));
    let Some(found) = found else {
        return Ok(false);
    };
    let health = field(found, "health");
    let state = field(found, "state");
    Ok(health.as_deref() == Some("healthy")
        || (health.as_deref() == Some("unknown") && state.as_deref() == Some("running")))
}

/// The pane `service` is declared at, when the session holds it.
fn pane_of<'p>(panes: &'p [Pane], service: &ServiceDecl) -> Option<&'p Pane> {
    let at = format!("{}.{}", service.target.window, service.target.pane);
    panes.iter().find(|pane| pane.target == at)
}

/// A failure of `up` that names the scope or the session in its own message.
fn refusal(message: String) -> ProviderFailure {
    ProviderFailure::new(1, message)
}

/// Kills the session after `message`, and fails with it; a kill that fails is appended.
fn teardown(client: &TmuxClient<'_>, name: &SessionName, message: String) -> ProviderFailure {
    match client.kill(name) {
        Ok(()) => refusal(message),
        Err(kill) => refusal(format!("{message}; {}", kill.message)),
    }
}

/// `services` in launch order: Kahn's algorithm over a FIFO queue seeded with the services that have no local
/// dependency in the selection, in declaration order. Services left in a cycle follow in declaration order.
fn in_dependency_order<'d>(scope: &str, services: Vec<&'d ServiceDecl>) -> Vec<&'d ServiceDecl> {
    let local = |service: &ServiceDecl| -> Vec<usize> {
        let mut found: Vec<usize> = Vec::new();
        for dep in &service.depends_on {
            let name = match dep.split_once('/') {
                Some((owner, rest)) if owner == scope => rest,
                Some(_) => continue,
                None => dep.as_str(),
            };
            if let Some(at) = services
                .iter()
                .position(|held| held.name == name && held.name != service.name)
                && !found.contains(&at)
            {
                found.push(at);
            }
        }
        found
    };
    let needs: Vec<Vec<usize>> = services.iter().map(|service| local(service)).collect();
    let mut waiting: Vec<usize> = needs.iter().map(Vec::len).collect();
    let mut queue: std::collections::VecDeque<usize> =
        (0..services.len()).filter(|at| waiting[*at] == 0).collect();
    let mut order: Vec<usize> = Vec::new();
    while let Some(at) = queue.pop_front() {
        order.push(at);
        for (dependent, deps) in needs.iter().enumerate() {
            if deps.contains(&at) {
                waiting[dependent] -= 1;
                if waiting[dependent] == 0 {
                    queue.push_back(dependent);
                }
            }
        }
    }
    let left: Vec<usize> = (0..services.len())
        .filter(|at| !order.contains(at))
        .collect();
    order.extend(left);
    order.into_iter().map(|at| services[at]).collect()
}

/// The absolute path of the layout hook of `scope`, when one is declared.
fn hook_path(
    call: &Invocation<'_, '_>,
    declarations: &Declarations,
    scope: &str,
) -> Option<PathBuf> {
    let declared = if scope == WORKSPACE_SCOPE {
        declarations.workspace_layout_hook.as_deref()
    } else {
        declarations.layout_hook.as_deref()
    }?;
    Some(
        call.root
            .join(".winter")
            .join("config")
            .join("service-tmux")
            .join(declared),
    )
}

/// Runs the layout hook in the new session. A failed hook leaves the session when it made two windows or more,
/// and tears it down otherwise.
fn run_hook(
    call: &mut Invocation<'_, '_>,
    client: &TmuxClient<'_>,
    name: &SessionName,
    scope: &str,
    root: &Path,
    hook: &Path,
    launch: &LaunchEnvironment,
) -> Result<(), ProviderFailure> {
    let value = match client.hook_client_value(name) {
        Ok(value) => value,
        Err(failure) => {
            let message = format!(
                "{scope}: could not read the tmux client of the layout hook: {}; the session {} was torn down",
                failure.message,
                name.as_str()
            );
            return Err(teardown(client, name, message));
        }
    };
    let mut overlay: Vec<(OsString, OsString)> = launch
        .env
        .iter()
        .filter(|(key, _)| {
            ![
                "TMUX_PANE",
                "WINTER_TMUX_SOCKET",
                "WINTER_TMUX_SESSION",
                "WINTER_TMUX_WORKTREE_DIR",
                "WINTER_ENV",
                "TMUX",
            ]
            .contains(&key.as_str())
        })
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
    overlay.extend([
        ("WINTER_TMUX_SOCKET".into(), SOCKET.into()),
        ("WINTER_TMUX_SESSION".into(), name.as_str().into()),
        ("WINTER_TMUX_WORKTREE_DIR".into(), root.as_os_str().into()),
        ("WINTER_ENV".into(), scope.into()),
        ("TMUX".into(), value.into()),
    ]);
    let pairs: Vec<(&OsStr, &OsStr)> = overlay
        .iter()
        .map(|(key, value)| (key.as_os_str(), value.as_os_str()))
        .collect();
    let args = [hook.as_os_str()];
    let mut hooked = helper_call(&args, root);
    let mut remove = hooked.remove.to_vec();
    remove.push(OsStr::new("TMUX_PANE"));
    hooked.remove = &remove;
    hooked.env = &pairs;
    hooked.stdin = crate::programs::Stdin::Inherit;
    let outcome = match call.programs.run(&hooked) {
        Ok(finished) if finished.exit == Exit::Code(0) => return Ok(()),
        Ok(finished) => format!(
            "exit {}: {}",
            finished.exit.number(),
            String::from_utf8_lossy(&finished.stderr).trim()
        ),
        Err(error) => format!("could not run it: {error}"),
    };
    let windows = match client.windows(name) {
        Ok(windows) => windows,
        Err(failure) => {
            return Err(refusal(format!(
                "{scope}: layout hook {} failed ({outcome}) and the windows of session {} could not be counted: \
                 {}; the session may remain",
                hook.display(),
                name.as_str(),
                failure.message
            )));
        }
    };
    if windows.len() >= 2 {
        return Err(refusal(format!(
            "{scope}: layout hook {} failed ({outcome}) after creating {} windows; partial session kept: \
             inspect with `winter service status {scope}`, stop with `winter service down {scope}`",
            hook.display(),
            windows.len()
        )));
    }
    let message = format!(
        "{scope}: layout hook {} failed ({outcome}); the session {} was torn down",
        hook.display(),
        name.as_str()
    );
    Err(teardown(client, name, message))
}

/// Removes the rotated segments of the logs of every declared service of `scope` that are older than the
/// retention. The first failure is one warning and ends the pruning.
fn prune(call: &mut Invocation<'_, '_>, declarations: &Declarations, scope: &str, root: &Path) {
    let directory = root.join(".winter").join("logs");
    let services = declared_in(declarations, scope);
    let retention =
        Duration::from_secs(u64::try_from(declarations.logs.retention_seconds).unwrap_or(0));
    let now = call.host.now();
    let outcome = (|| -> io::Result<()> {
        for entry in call.host.list_dir(&directory)? {
            let Some(file) = entry.to_str() else {
                continue;
            };
            if !services
                .iter()
                .any(|service| is_segment(file, &service.name))
            {
                continue;
            }
            let path = directory.join(file);
            let Some(id) = call.host.file_id(&path) else {
                continue;
            };
            if now - id.modified > retention {
                match call.host.remove(&path) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    other => other?,
                }
            }
        }
        Ok(())
    })();
    if let Err(error) = outcome {
        let note = format!(
            "warning: {scope}: could not prune rotated logs in {}: {error}",
            directory.display()
        );
        diagnostics::notice(call.diagnostics.err, &note);
    }
}

/// Whether `file` is `<name>.log.` followed by ASCII digits alone.
fn is_segment(file: &str, name: &str) -> bool {
    file.strip_prefix(name)
        .and_then(|rest| rest.strip_prefix(".log."))
        .is_some_and(|digits| {
            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::io;
    use std::path::Path;
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::{Call, Finished, RunPrograms, Stdin};
    use crate::services::host::{MemoryHost, ProviderHost};
    use crate::services::provider::ServiceProvider;
    use crate::services::tmux::Tmux;

    const CONFIG: &str = "/ws/.winter/config/service-tmux/config.toml";
    const HOOK: &str = "/ws/.winter/config/service-tmux/layout.sh";
    const OWNED: &str = "winter-alpha\t/ws\talpha\n";

    fn service(name: &str, target: &str, extra: &str) -> String {
        format!(
            "[[service]]\nname = \"{name}\"\ntarget = \"{target}\"\nscope = \"project\"\ncmd = \"run {name}\"\n{extra}\n"
        )
    }

    /// `api` (0.0) depends on `db` (0.1); `web` (0.2) stands alone.
    fn declared() -> String {
        [
            service("api", "0.0", "depends_on = [\"db\"]"),
            service("db", "0.1", ""),
            service("web", "0.2", ""),
        ]
        .concat()
    }

    /// One recorded program call.
    #[derive(Clone, Debug)]
    struct Recorded {
        line: String,
        env: Vec<(String, String)>,
        remove: Vec<String>,
        inherits: bool,
        cwd: String,
        program: String,
        shared: bool,
        interruptible: bool,
        null_stdin: bool,
    }

    #[derive(Default)]
    struct Script {
        answers: Vec<(&'static str, io::Result<Finished>)>,
        /// Answers taken in turn per pattern, the last one repeating; they take precedence.
        sequences: Mutex<Vec<(&'static str, std::collections::VecDeque<Finished>)>>,
        calls: Mutex<Vec<Recorded>>,
    }

    impl Script {
        fn answering(mut self, pattern: &'static str, finished: Finished) -> Self {
            self.answers.push((pattern, Ok(finished)));
            self
        }

        fn sequenced(self, pattern: &'static str, answers: Vec<Finished>) -> Self {
            self.sequences
                .lock()
                .expect("sequences")
                .push((pattern, answers.into()));
            self
        }

        fn overriding(mut self, pattern: &'static str, finished: Finished) -> Self {
            self.answers.insert(0, (pattern, Ok(finished)));
            self
        }

        fn calls(&self) -> Vec<Recorded> {
            self.calls.lock().expect("calls").clone()
        }

        fn lines(&self) -> Vec<String> {
            self.calls().into_iter().map(|call| call.line).collect()
        }

        fn sent(&self) -> Vec<String> {
            self.lines()
                .into_iter()
                .filter(|line| line.contains("send-keys"))
                .collect()
        }

        fn ran(&self, word: &str) -> bool {
            self.lines().iter().any(|line| line.contains(word))
        }
    }

    impl RunPrograms for Script {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let text = |value: &OsStr| value.to_string_lossy().into_owned();
            let line = call
                .args
                .iter()
                .map(|word| text(word))
                .collect::<Vec<_>>()
                .join(" ");
            self.calls.lock().expect("calls").push(Recorded {
                line: line.clone(),
                env: call
                    .env
                    .iter()
                    .map(|(key, value)| (text(key), text(value)))
                    .collect(),
                remove: call.remove.iter().map(|name| text(name)).collect(),
                inherits: matches!(call.stdin, Stdin::Inherit),
                cwd: call.cwd.to_string_lossy().into_owned(),
                program: call.program.name().to_owned(),
                shared: matches!(call.group, crate::programs::Group::Shared),
                interruptible: call.interrupts.is_some(),
                null_stdin: matches!(call.stdin, Stdin::Null),
            });
            for (pattern, queue) in self.sequences.lock().expect("sequences").iter_mut() {
                if line.contains(*pattern) {
                    let next = if queue.len() > 1 {
                        queue.pop_front().expect("answer")
                    } else {
                        queue.front().expect("answer").clone()
                    };
                    return Ok(next);
                }
            }
            for (pattern, answer) in &self.answers {
                if line.contains(pattern) {
                    return match answer {
                        Ok(finished) => Ok(finished.clone()),
                        Err(error) => Err(io::Error::new(error.kind(), error.to_string())),
                    };
                }
            }
            Ok(done(""))
        }
    }

    fn done(stdout: &str) -> Finished {
        Finished {
            exit: crate::programs::Exit::Code(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    /// A status document of `env` holding `name`.
    fn status(env: &str, name: &str, state: &str, health: &str) -> Finished {
        done(&format!(
            "{{\"envs\":[{{\"env\":\"{env}\",\"services\":[{{\"name\":\"{name}\",\"state\":\"{state}\",\"health\":\"{health}\"}}]}}]}}"
        ))
    }

    fn ended(code: i32, stderr: &str) -> Finished {
        Finished {
            exit: crate::programs::Exit::Code(code),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    /// A session list of `rows`, the three panes of the layout, and one window.
    fn serving(rows: &str) -> Script {
        Script::default()
            .answering("list-sessions", done(rows))
            .answering("list-panes", done("0.0 101\n0.1 102\n0.2 103\n"))
            .answering("list-windows", done("0\n"))
            .answering("display-message", done("/tmp/tmux-1/winter,4242,$7\n"))
            .answering(
                "service status alpha/db",
                status("alpha", "db", "running", "healthy"),
            )
    }

    struct Started {
        answer: Result<(), ProviderFailure>,
        err: String,
        host: MemoryHost,
    }

    fn host() -> MemoryHost {
        let host = MemoryHost::default();
        host.state
            .lock()
            .expect("state")
            .executable
            .insert("/usr/bin/tmux".into());
        host
    }

    fn start(programs: &Script, service: Option<&str>) -> Started {
        start_with(host(), programs, &declared(), "alpha", service)
    }

    fn start_with(
        host: MemoryHost,
        programs: &Script,
        config: &str,
        scope: &str,
        service: Option<&str>,
    ) -> Started {
        let files = MemoryFiles::default().with(CONFIG, config.as_bytes());
        let snapshot = ProcessEnv::from_vars([("PATH".into(), "/usr/bin".into())]);
        let interrupts = Interrupts::new();
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let mut call = Invocation {
            root: Path::new("/ws"),
            service_prefix: "winter",
            ports_per_env: 10,
            snapshot: &snapshot,
            files: &files,
            host: &host,
            programs,
            interrupts: &interrupts,
            diagnostics: &mut diagnostics,
        };
        let target = Target {
            scope: scope.to_owned(),
            service: service.map(str::to_owned),
        };
        let launch = LaunchEnvironment {
            remove: Vec::new(),
            env: vec![
                ("WINTER_ENV_NAME".into(), "alpha".into()),
                ("TMUX_PANE".into(), "%9".into()),
            ],
        };
        let provider: &dyn ServiceProvider = &Tmux;
        let answer = provider.up(&mut call, &target, &launch, Duration::from_secs(1));
        Started {
            answer,
            err: String::from_utf8(err).expect("utf-8"),
            host,
        }
    }

    fn failure(started: &Started) -> &str {
        &started.answer.as_ref().expect_err("a failure").message
    }

    fn hooked() -> String {
        format!("layout_hook = \"layout.sh\"\n{}", declared())
    }

    fn with_hook(host: &MemoryHost) {
        host.create_dir_all(Path::new("/ws/.winter/config/service-tmux"), 0o755)
            .expect("dir");
        host.replace(Path::new(HOOK), b"#!/bin/sh\n").expect("hook");
        host.state
            .lock()
            .expect("state")
            .executable
            .insert(HOOK.into());
    }

    fn names<'d>(services: &[&'d ServiceDecl]) -> Vec<&'d str> {
        services
            .iter()
            .map(|service| service.name.as_str())
            .collect()
    }

    fn decl(name: &str, deps: &[&str]) -> ServiceDecl {
        let extra = if deps.is_empty() {
            String::new()
        } else {
            let list: Vec<String> = deps.iter().map(|dep| format!("\"{dep}\"")).collect();
            format!("depends_on = [{}]", list.join(", "))
        };
        let text = service(name, "0.0", &extra);
        let files = MemoryFiles::default().with(CONFIG, text.as_bytes());
        let mut sink = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut sink,
            log: Log::DEFAULT,
        };
        let loaded = declarations::load(&files, Path::new("/ws"), &mut diagnostics).expect("loads");
        loaded.services[0].clone()
    }

    #[test]
    fn order_runs_a_dependent_after_its_dependency_and_keeps_declaration_order_otherwise() {
        let (a, b, c) = (decl("a", &[]), decl("b", &["a"]), decl("c", &[]));
        let ordered = in_dependency_order("alpha", vec![&a, &b, &c]);
        assert_eq!(names(&ordered), ["a", "c", "b"]);
    }

    #[test]
    fn order_counts_only_selected_local_dependencies() {
        let (a, b) = (decl("a", &["alpha/b", "beta/b", "missing"]), decl("b", &[]));
        assert_eq!(
            names(&in_dependency_order("alpha", vec![&a, &b])),
            ["b", "a"]
        );
        assert_eq!(names(&in_dependency_order("alpha", vec![&a])), ["a"]);
        let beta = decl("c", &["beta/c"]);
        assert_eq!(names(&in_dependency_order("alpha", vec![&beta])), ["c"]);
    }

    #[test]
    fn order_appends_a_cycle_in_declaration_order() {
        let (a, b, c) = (decl("a", &["b"]), decl("b", &["a"]), decl("c", &[]));
        let ordered = in_dependency_order("alpha", vec![&a, &b, &c]);
        assert_eq!(names(&ordered), ["c", "a", "b"]);
    }

    #[test]
    fn an_absent_session_is_created_marked_and_sent_each_line_in_dependency_order() {
        let programs = serving("");
        let started = start(&programs, None);

        assert_eq!(started.answer, Ok(()));
        assert_eq!(
            started.err,
            "waiting for dependency alpha/db\nstarted in session winter-alpha\n"
        );
        let lines = programs.lines();
        let create = lines
            .iter()
            .position(|l| l.contains("new-session"))
            .expect("create");
        let first = lines
            .iter()
            .position(|l| l.contains("send-keys"))
            .expect("send");
        assert!(create < first);
        let sent = programs.sent();
        assert_eq!(sent.len(), 3);
        assert!(sent[0].contains("=winter-alpha:0.1") && sent[0].contains("=== db ==="));
        assert!(sent[1].contains("=winter-alpha:0.2") && sent[1].contains("=== web ==="));
        assert!(sent[2].contains("=winter-alpha:0.0") && sent[2].contains("=== api ==="));
        assert!(started.host.is_dir(Path::new("/ws/alpha/.winter/logs")));
    }

    fn start_budget(
        host: MemoryHost,
        programs: &Script,
        config: &str,
        budget: Duration,
    ) -> Started {
        let files = MemoryFiles::default().with(CONFIG, config.as_bytes());
        let snapshot = ProcessEnv::from_vars([("PATH".into(), "/usr/bin".into())]);
        let interrupts = Interrupts::new();
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let mut call = Invocation {
            root: Path::new("/ws"),
            service_prefix: "winter",
            ports_per_env: 10,
            snapshot: &snapshot,
            files: &files,
            host: &host,
            programs,
            interrupts: &interrupts,
            diagnostics: &mut diagnostics,
        };
        let target = Target {
            scope: "alpha".to_owned(),
            service: None,
        };
        let launch = LaunchEnvironment {
            remove: Vec::new(),
            env: Vec::new(),
        };
        let provider: &dyn ServiceProvider = &Tmux;
        let answer = provider.up(&mut call, &target, &launch, budget);
        Started {
            answer,
            err: String::from_utf8(err).expect("utf-8"),
            host,
        }
    }

    #[test]
    fn a_dependency_healthy_on_the_second_poll_is_followed_by_the_send_after_one_second() {
        let programs = serving("").sequenced(
            "service status alpha/db",
            vec![
                status("alpha", "db", "running", "unhealthy"),
                status("alpha", "db", "running", "healthy"),
            ],
        );
        let started = start_budget(host(), &programs, &declared(), Duration::from_secs(30));

        assert_eq!(started.answer, Ok(()));
        let lines = programs.lines();
        let polls: Vec<usize> = (0..lines.len())
            .filter(|at| lines[*at].contains("service status"))
            .collect();
        assert_eq!(polls.len(), 2);
        let api = lines
            .iter()
            .position(|l| l.contains("send-keys") && l.contains("=== api ==="))
            .expect("api sent");
        assert!(polls[1] < api);
        assert_eq!(started.host.monotonic(), Duration::from_secs(1));
        let poll = &programs.calls()[polls[0]];
        assert_eq!(poll.program, "winter-workspace");
        assert_eq!(poll.line, "service status alpha/db --json");
        assert_eq!(poll.cwd, "/ws");
        assert!(poll.shared && poll.interruptible && poll.null_stdin);
    }

    fn readiness(state: &str, health: &str) -> bool {
        let programs = serving("").overriding(
            "service status alpha/db",
            status("alpha", "db", state, health),
        );
        let started = start_budget(host(), &programs, &declared(), Duration::from_secs(1));
        started.answer.is_ok()
    }

    #[test]
    fn unknown_health_is_ready_only_while_running() {
        assert!(readiness("running", "healthy"));
        assert!(readiness("running", "unknown"));
        assert!(!readiness("stopped", "unknown"));
        assert!(!readiness("running", "unhealthy"));
    }

    #[test]
    fn a_failed_exit_or_unparseable_stdout_or_another_service_is_not_ready() {
        for answer in [
            ended(1, "no"),
            done("not json"),
            status("alpha", "cache", "running", "healthy"),
            status("beta", "db", "running", "healthy"),
        ] {
            let programs = serving("").overriding("service status alpha/db", answer);
            let started = start_budget(host(), &programs, &declared(), Duration::from_secs(1));
            assert!(started.answer.is_err());
        }
    }

    #[test]
    fn a_dependency_never_ready_fails_naming_the_service_and_the_sent_and_unsent_and_kills_nothing()
    {
        let programs = serving("").overriding("service status alpha/db", ended(1, "no"));
        let started = start_budget(host(), &programs, &declared(), Duration::from_secs(2));

        assert_eq!(
            failure(&started),
            "alpha: service 'api' timed out waiting for dependency alpha/db; sent: db, web; not sent: api"
        );
        assert_eq!(started.host.monotonic(), Duration::from_secs(2));
        assert!(!programs.ran("kill-"));
        assert_eq!(programs.sent().len(), 2);
    }

    #[test]
    fn a_zero_budget_waits_one_hundred_and_twenty_seconds() {
        let programs = serving("").overriding("service status alpha/db", ended(1, "no"));
        let started = start_budget(host(), &programs, &declared(), Duration::ZERO);

        assert!(started.answer.is_err());
        assert_eq!(started.host.monotonic(), Duration::from_secs(120));
    }

    #[test]
    fn a_pattern_with_a_scope_is_polled_as_given() {
        let config = [
            service("api", "0.0", "depends_on = [\"workspace/db\"]"),
            service("db", "0.1", ""),
        ]
        .concat();
        let programs = serving("").answering(
            "service status workspace/db",
            status("workspace", "db", "running", "healthy"),
        );
        let started = start_budget(host(), &programs, &config, Duration::from_secs(1));

        assert_eq!(started.answer, Ok(()));
        assert!(programs.ran("service status workspace/db --json"));
        assert!(started.err.contains("waiting for dependency workspace/db"));
    }

    #[test]
    fn a_winter_that_cannot_be_started_fails_at_once_naming_the_pattern() {
        let mut programs = serving("");
        programs.answers.insert(
            0,
            (
                "service status",
                Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no winter-workspace",
                )),
            ),
        );
        let started = start_budget(host(), &programs, &declared(), Duration::from_secs(30));

        let message = failure(&started);
        assert!(message.contains("winter-workspace") && message.contains("alpha/db"));
        assert_eq!(started.host.monotonic(), Duration::ZERO);
    }

    #[test]
    fn an_interrupt_pending_after_a_poll_returns_without_another_send() {
        let programs = serving("");
        let host = host();
        let files = MemoryFiles::default().with(CONFIG, declared().as_bytes());
        let snapshot = ProcessEnv::from_vars([("PATH".into(), "/usr/bin".into())]);
        let interrupts = Interrupts::new();
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let mut call = Invocation {
            root: Path::new("/ws"),
            service_prefix: "winter",
            ports_per_env: 10,
            snapshot: &snapshot,
            files: &files,
            host: &host,
            programs: &programs,
            interrupts: &interrupts,
            diagnostics: &mut diagnostics,
        };
        let target = Target {
            scope: "alpha".to_owned(),
            service: None,
        };
        let launch = LaunchEnvironment {
            remove: Vec::new(),
            env: Vec::new(),
        };
        // The interrupt lands once the dependency's own line was sent, while the poll runs.
        interrupts.note();
        let answer = (&Tmux as &dyn ServiceProvider).up(
            &mut call,
            &target,
            &launch,
            Duration::from_secs(30),
        );

        assert_eq!(answer, Ok(()));
        let sent = programs.sent();
        assert_eq!(sent.len(), 2);
        assert!(sent[0].contains("=== db ===") && sent[1].contains("=== web ==="));
        let polls = programs
            .lines()
            .iter()
            .filter(|line| line.contains("service status"))
            .count();
        assert_eq!(polls, 1);
        assert_eq!(host.monotonic(), Duration::ZERO);
    }

    #[test]
    fn a_selected_service_brings_its_dependency_and_sends_nothing_else() {
        let programs = serving("");
        let started = start(&programs, Some("api"));

        assert_eq!(started.answer, Ok(()));
        let sent = programs.sent();
        assert_eq!(sent.len(), 2);
        assert!(sent[0].contains("=== db ===") && sent[1].contains("=== api ==="));
    }

    #[test]
    fn a_foreign_session_fails_naming_it_and_the_owner_and_changes_nothing() {
        let programs = serving("winter-alpha\t/other\talpha\n");
        let started = start(&programs, None);

        let message = failure(&started);
        assert!(
            message.contains("winter-alpha") && message.contains("/other"),
            "{message}"
        );
        assert!(!programs.ran("new-session") && programs.sent().is_empty());
    }

    #[test]
    fn an_unmarked_session_fails_with_the_options() {
        let programs = serving("winter-alpha\t\t\n");
        let started = start(&programs, None);

        let message = failure(&started);
        assert!(
            message.contains("tmux -L winter kill-session -t '=winter-alpha:'")
                && message.contains("session_prefix"),
            "{message}"
        );
        assert!(!programs.ran("new-session") && programs.sent().is_empty());
    }

    #[test]
    fn a_whole_up_of_a_running_session_is_one_notice_naming_the_missing_panes() {
        let programs = serving(OWNED).overriding("list-panes", done("0.0 101\n0.1 102\n"));
        let started = start(&programs, None);

        assert_eq!(started.answer, Ok(()));
        assert_eq!(
            started.err,
            "session winter-alpha is already running; no pane for web\n"
        );
        assert!(programs.sent().is_empty());
        assert!(!programs.ran("pgrep"));
    }

    #[test]
    fn a_partial_up_launches_only_the_selected_pane_that_is_idle() {
        let programs = serving(OWNED)
            .answering("pgrep -P 101", done("201\n"))
            .answering("pgrep -P 102", ended(1, ""));
        let started = start(&programs, Some("api"));

        assert_eq!(started.answer, Ok(()));
        let sent = programs.sent();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].contains("=winter-alpha:0.1") && sent[0].contains("=== db ==="));
        assert!(!programs.ran("pgrep -P 103"));
        assert!(!programs.ran("new-session"));
    }

    #[test]
    fn a_partial_up_skips_a_service_without_its_pane_silently() {
        let programs = serving(OWNED)
            .overriding("list-panes", done("0.1 102\n"))
            .answering("pgrep -P 102", ended(1, ""));
        let started = start(&programs, Some("api"));

        assert_eq!(started.answer, Ok(()));
        assert_eq!(programs.sent().len(), 1);
        assert_eq!(started.err, "started in session winter-alpha\n");
    }

    #[test]
    fn a_partial_up_never_resolves_the_env_of_a_busy_service() {
        let config = [
            service(
                "api",
                "0.0",
                "depends_on = [\"db\"]\n[service.env]\nK = \"${UNSET_NAME}\"",
            ),
            service("db", "0.1", ""),
            service("web", "0.2", ""),
        ]
        .concat();
        let programs = serving(OWNED)
            .answering("pgrep -P 101", done("201\n"))
            .answering("pgrep -P 102", ended(1, ""));
        let started = start_with(host(), &programs, &config, "alpha", Some("api"));

        assert_eq!(started.answer, Ok(()));
        assert_eq!(programs.sent().len(), 1);
    }

    #[test]
    fn a_process_table_error_fails_a_partial_up_naming_the_service_before_any_send() {
        let programs = serving(OWNED).answering("pgrep -P 102", ended(2, "bad option"));
        let started = start(&programs, Some("db"));

        let message = failure(&started);
        assert!(
            message.contains("db") && message.contains("bad option"),
            "{message}"
        );
        assert!(programs.sent().is_empty());
    }

    fn retrying(extra: &str) -> String {
        service(
            "api",
            "0.0",
            &format!("startup = {{ retries = 2 }}\n{extra}"),
        )
    }

    fn start_retrying(host: MemoryHost, programs: &Script, config: &str) -> Started {
        start_with(host, programs, config, "alpha", None)
    }

    #[test]
    fn a_pane_with_a_child_after_the_settle_is_not_retried() {
        let programs = serving("").answering("pgrep -P 101", done("201\n"));
        let started = start_retrying(host(), &programs, &retrying(""));

        assert_eq!(started.answer, Ok(()));
        assert_eq!(programs.sent().len(), 1);
        assert!(!started.err.contains("retrying"));
        assert!(started.host.monotonic() >= Duration::from_millis(500));
    }

    #[test]
    fn a_pane_that_never_gets_a_child_is_terminated_and_sent_again_per_retry_then_up_fails() {
        let programs = serving("").answering("pgrep -P 101", ended(1, ""));
        let started = start_retrying(host(), &programs, &retrying(""));

        let message = failure(&started);
        assert!(message.contains("api"), "{message}");
        assert_eq!(programs.sent().len(), 3);
        let first = started.err.find("retrying api (attempt 1/2)").expect("1/2");
        let second = started.err.find("retrying api (attempt 2/2)").expect("2/2");
        assert!(first < second);
        assert!(!started.err.contains("attempt 3/2"));
    }

    #[test]
    fn a_child_after_the_first_attempt_stops_the_retries() {
        let programs = serving("").sequenced(
            "pgrep -P 101",
            vec![ended(1, ""), ended(1, ""), ended(1, ""), done("201\n")],
        );
        let started = start_retrying(host(), &programs, &retrying(""));

        assert_eq!(started.answer, Ok(()));
        assert_eq!(programs.sent().len(), 2);
        assert!(started.err.contains("retrying api (attempt 1/2)"));
        assert!(!started.err.contains("attempt 2/2"));
    }

    #[test]
    fn an_unsupported_os_sends_nothing_more_and_fails_naming_the_service_and_the_failure() {
        let host = host();
        host.state.lock().expect("state").os = "macos";
        let programs = serving("").answering("pgrep -P 101", ended(1, ""));
        let started = start_retrying(host, &programs, &retrying(""));

        let message = failure(&started);
        assert!(
            message.contains("api") && message.contains("not supported on macos"),
            "{message}"
        );
        assert_eq!(programs.sent().len(), 1);
    }

    #[test]
    fn a_process_error_ends_the_attempts_of_that_service() {
        let programs = serving("").answering("pgrep -P 101", ended(2, "bad option"));
        let started = start_retrying(host(), &programs, &retrying(""));

        let message = failure(&started);
        assert!(
            message.contains("api") && message.contains("bad option"),
            "{message}"
        );
        assert_eq!(programs.sent().len(), 1);
        assert!(!started.err.contains("retrying"));
    }

    #[test]
    fn an_interactive_service_and_one_without_retries_are_not_candidates() {
        let config = [
            "[[service]]\nname = \"api\"\ntarget = \"0.0\"\nscope = \"project\"\ncmd = \"\"\n"
                .to_owned(),
            service("db", "0.1", "startup = { retries = 0 }"),
            service("web", "0.2", ""),
        ]
        .concat();
        let programs = serving("");
        let started = start_retrying(host(), &programs, &config);

        assert_eq!(started.answer, Ok(()));
        assert!(!programs.ran("pgrep"));
        assert!(started.host.monotonic() < Duration::from_millis(500));
    }

    #[test]
    fn a_failing_service_does_not_stop_the_others_and_each_is_named() {
        let config = [
            service("api", "0.0", "startup = { retries = 1 }"),
            service("db", "0.1", "startup = { retries = 1 }"),
            service("web", "0.2", "startup = { retries = 1 }"),
        ]
        .concat();
        let programs = serving("")
            .answering("pgrep -P 102", done("201\n"))
            .answering("pgrep", ended(1, ""));
        let started = start_retrying(host(), &programs, &config);

        let message = failure(&started);
        assert!(
            message.contains("api") && message.contains("web") && !message.contains("db"),
            "{message}"
        );
        assert!(started.err.contains("retrying web (attempt 1/1)"));
    }

    #[test]
    fn a_partial_up_retries_only_the_services_it_launched() {
        let config = [
            service("api", "0.0", "startup = { retries = 1 }"),
            service("db", "0.1", "startup = { retries = 1 }"),
            service("web", "0.2", ""),
        ]
        .concat();
        let programs = serving(OWNED)
            .sequenced("pgrep -P 101", vec![done("201\n")])
            .answering("pgrep -P 102", ended(1, ""));
        let started = start_with(host(), &programs, &config, "alpha", Some("db"));

        let message = failure(&started);
        assert!(
            message.contains("db") && !message.contains("api"),
            "{message}"
        );
        assert!(started.err.contains("retrying db (attempt 1/1)"));
        assert!(!programs.ran("pgrep -P 101"));
    }

    #[test]
    fn a_launch_refusal_ends_up_before_any_mutation() {
        let config = service("api", "0.0", "cwd = \"/abs\"");
        let programs = serving("");
        let started = start_with(host(), &programs, &config, "alpha", None);

        assert!(failure(&started).contains("api"));
        assert!(!programs.ran("new-session"));
    }

    #[test]
    fn a_missing_pane_kills_the_session_and_names_each_service_with_its_target() {
        let programs = serving("").overriding("list-panes", done("0.0 101\n"));
        let started = start(&programs, None);

        let message = failure(&started);
        assert!(
            message.contains("db@0.1") && message.contains("web@0.2"),
            "{message}"
        );
        assert!(programs.ran("kill-session"));
        assert!(programs.sent().is_empty());
    }

    #[test]
    fn a_log_directory_failure_sends_nothing_and_kills_nothing() {
        let host = host();
        host.state.lock().expect("state").errors.insert(
            ("create_dir_all", "/ws/alpha/.winter/logs".into()),
            Box::new(|| io::Error::from(io::ErrorKind::PermissionDenied)),
        );
        let programs = serving("");
        let started = start_with(host, &programs, &declared(), "alpha", None);

        assert!(failure(&started).contains("/ws/alpha/.winter/logs"));
        assert!(programs.sent().is_empty());
        assert!(!programs.ran("kill-session"));
    }

    #[test]
    fn a_hook_that_is_not_an_executable_file_fails_before_the_session_is_created() {
        let programs = serving("");
        let started = start_with(host(), &programs, &hooked(), "alpha", None);

        assert!(failure(&started).contains("layout.sh"));
        assert!(!programs.ran("new-session"));

        let present = host();
        present
            .create_dir_all(Path::new("/ws/.winter/config/service-tmux"), 0o755)
            .expect("dir");
        present.replace(Path::new(HOOK), b"x").expect("hook");
        let programs = serving("");
        let started = start_with(present, &programs, &hooked(), "alpha", None);
        assert!(failure(&started).contains("layout.sh"));
        assert!(!programs.ran("new-session"));
    }

    #[test]
    fn the_hook_runs_by_path_in_the_scope_root_with_its_environment() {
        let host = host();
        with_hook(&host);
        let programs = serving("");
        let started = start_with(host, &programs, &hooked(), "alpha", None);

        assert_eq!(started.answer, Ok(()));
        let hook = programs
            .calls()
            .into_iter()
            .find(|call| call.line == HOOK)
            .expect("hook ran");
        assert_eq!(hook.cwd, "/ws/alpha");
        assert!(hook.inherits);
        assert!(hook.remove.contains(&"TMUX_PANE".to_owned()));
        assert_eq!(
            hook.env,
            [
                ("WINTER_ENV_NAME", "alpha"),
                ("WINTER_TMUX_SOCKET", "winter"),
                ("WINTER_TMUX_SESSION", "winter-alpha"),
                ("WINTER_TMUX_WORKTREE_DIR", "/ws/alpha"),
                ("WINTER_ENV", "alpha"),
                ("TMUX", "/tmp/tmux-1/winter,4242,7"),
            ]
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
        );
        let lines = programs.lines();
        let at = |word: &str| lines.iter().position(|l| l.contains(word)).expect(word);
        assert!(
            at("new-session") < at("display-message") && at("display-message") < at("list-panes")
        );
    }

    #[test]
    fn the_workspace_scope_runs_its_own_hook() {
        let host = host();
        host.create_dir_all(Path::new("/ws/.winter/config/service-tmux"), 0o755)
            .expect("dir");
        host.replace(Path::new("/ws/.winter/config/service-tmux/ws.sh"), b"x")
            .expect("hook");
        host.state
            .lock()
            .expect("state")
            .executable
            .insert("/ws/.winter/config/service-tmux/ws.sh".into());
        let config = format!(
            "workspace_layout_hook = \"ws.sh\"\nlayout_hook = \"layout.sh\"\n{}",
            service("proxy", "0.0", "").replace("scope = \"project\"", "scope = \"workspace\"")
        );
        let programs = serving("").overriding("list-panes", done("0.0 101\n"));
        let started = start_with(host, &programs, &config, "workspace", None);

        assert_eq!(started.answer, Ok(()));
        assert!(
            programs
                .lines()
                .iter()
                .any(|l| l == "/ws/.winter/config/service-tmux/ws.sh")
        );
        let hook = programs
            .calls()
            .into_iter()
            .find(|c| c.line.ends_with("ws.sh"))
            .expect("ran");
        assert_eq!(hook.cwd, "/ws");
    }

    #[test]
    fn a_failing_hook_with_one_window_tears_the_session_down() {
        let host = host();
        with_hook(&host);
        let programs = serving("").answering(HOOK, ended(3, "boom"));
        let started = start_with(host, &programs, &hooked(), "alpha", None);

        let message = failure(&started);
        assert!(
            message.contains("exit 3") && message.contains("boom") && message.contains("torn down"),
            "{message}"
        );
        assert!(programs.ran("kill-session"));
        assert!(programs.sent().is_empty());
    }

    #[test]
    fn a_failing_hook_with_two_windows_keeps_the_session_and_sends_nothing() {
        let host = host();
        with_hook(&host);
        let programs = serving("")
            .answering(HOOK, ended(3, "boom"))
            .overriding("list-windows", done("0\n1\n"));
        let started = start_with(host, &programs, &hooked(), "alpha", None);

        let message = failure(&started);
        assert!(
            message.contains("2 windows")
                && message.contains("partial session kept")
                && message.contains("winter service down alpha"),
            "{message}"
        );
        assert!(!programs.ran("kill-session") && programs.sent().is_empty());
    }

    #[test]
    fn a_window_count_failure_says_the_session_may_remain() {
        let host = host();
        with_hook(&host);
        let programs = serving("")
            .answering(HOOK, ended(3, "boom"))
            .overriding("list-windows", ended(1, "no server"));
        let started = start_with(host, &programs, &hooked(), "alpha", None);

        assert!(failure(&started).contains("may remain"));
        assert!(!programs.ran("kill-session"));
    }

    #[test]
    fn a_hook_client_value_failure_kills_the_session() {
        let host = host();
        with_hook(&host);
        let programs = serving("").overriding("display-message", ended(1, "gone"));
        let started = start_with(host, &programs, &hooked(), "alpha", None);

        assert!(failure(&started).contains("torn down"));
        assert!(programs.ran("kill-session"));
        assert!(!programs.lines().iter().any(|line| line == HOOK));
    }

    #[test]
    fn a_failed_teardown_is_appended_to_the_failure() {
        let programs = serving("")
            .overriding("list-panes", done("0.0 101\n"))
            .overriding("kill-session", ended(2, "cannot kill"));
        let started = start(&programs, None);

        let message = failure(&started);
        assert!(
            message.contains("db@0.1") && message.contains("cannot kill"),
            "{message}"
        );
    }

    /// A host holding rotated segments of `api` stamped at different times, with now set to `age` seconds later.
    fn aged(age: u64) -> MemoryHost {
        let host = host();
        let logs = Path::new("/ws/alpha/.winter/logs");
        host.create_dir_all(logs, 0o777).expect("dir");
        for file in [
            "api.log.1",
            "api.log",
            "api.log.x",
            "api.log.",
            "other.log.2",
            "web.log.12",
        ] {
            host.replace(&logs.join(file), b"x").expect("file");
        }
        host.sleep(Duration::from_secs(age));
        host.replace(&logs.join("api.log.2"), b"x").expect("fresh");
        host
    }

    #[test]
    fn retention_removes_only_old_rotated_segments_of_declared_services() {
        let host = aged(1000);
        let config = format!("[logs]\nretention_seconds = 500\n{}", declared());
        let programs = serving("");
        let started = start_with(host, &programs, &config, "alpha", None);

        assert_eq!(started.answer, Ok(()));
        let logs = Path::new("/ws/alpha/.winter/logs");
        let left = started.host.list_dir(logs).expect("list");
        let mut left: Vec<_> = left
            .iter()
            .map(|f| f.to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "api.log",
                "api.log.",
                "api.log.2",
                "api.log.x",
                "other.log.2"
            ]
        );
    }

    #[test]
    fn an_enormous_retention_prunes_nothing_and_does_not_panic() {
        let host = aged(1000);
        let config = format!("[logs]\nretention_seconds = 9000000000000\n{}", declared());
        let programs = serving("");
        let started = start_with(host, &programs, &config, "alpha", None);

        assert_eq!(started.answer, Ok(()));
        let left = started
            .host
            .list_dir(Path::new("/ws/alpha/.winter/logs"))
            .expect("list");
        assert!(left.iter().any(|f| f == "api.log.1"));
    }

    #[test]
    fn a_retention_of_zero_prunes_nothing() {
        let host = aged(1000);
        let config = format!("[logs]\nretention_seconds = 0\n{}", declared());
        let programs = serving("");
        let started = start_with(host, &programs, &config, "alpha", None);

        assert_eq!(started.answer, Ok(()));
        let left = started
            .host
            .list_dir(Path::new("/ws/alpha/.winter/logs"))
            .expect("list");
        assert!(left.iter().any(|f| f == "api.log.1"));
    }

    #[test]
    fn retention_does_not_run_for_a_running_session() {
        let host = aged(1000);
        let config = format!("[logs]\nretention_seconds = 500\n{}", declared());
        let programs = serving(OWNED).answering("pgrep", ended(1, ""));
        let started = start_with(host, &programs, &config, "alpha", Some("api"));

        assert_eq!(started.answer, Ok(()));
        let left = started
            .host
            .list_dir(Path::new("/ws/alpha/.winter/logs"))
            .expect("list");
        assert!(left.iter().any(|f| f == "api.log.1"));
    }

    #[test]
    fn a_pruning_failure_is_one_warning_and_up_continues() {
        let host = aged(1000);
        host.state.lock().expect("state").errors.insert(
            ("remove", "/ws/alpha/.winter/logs/api.log.1".into()),
            Box::new(|| io::Error::from(io::ErrorKind::PermissionDenied)),
        );
        let config = format!("[logs]\nretention_seconds = 500\n{}", declared());
        let programs = serving("");
        let started = start_with(host, &programs, &config, "alpha", None);

        assert_eq!(started.answer, Ok(()));
        let warnings = started
            .err
            .lines()
            .filter(|l| l.starts_with("warning:"))
            .count();
        assert_eq!(warnings, 1, "{}", started.err);
        assert_eq!(programs.sent().len(), 3);
    }

    #[test]
    fn a_launch_refusal_prunes_nothing() {
        let host = aged(1000);
        let config = format!(
            "[logs]\nretention_seconds = 500\n{}",
            service("api", "0.0", "cwd = \"/abs\"")
        );
        let programs = serving("");
        let started = start_with(host, &programs, &config, "alpha", None);

        assert!(started.answer.is_err());
        let left = started
            .host
            .list_dir(Path::new("/ws/alpha/.winter/logs"))
            .expect("list");
        assert!(left.iter().any(|f| f == "api.log.1"));
    }
}
