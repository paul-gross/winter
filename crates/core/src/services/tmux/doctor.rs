//! The checks of the tmux provider for `winter doctor`: the prerequisites, the declarations, the shared server, and
//! the sessions this workspace left under another name. Every check only reads: no call starts a server, changes a
//! session, or signals, and nothing is written.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::time::Duration;

use super::client::{
    Ownership, SERVER_PATH, SessionName, SessionRow, TmuxClient, classify, is_kept,
    server_environment,
};
use super::declarations::{self, Declarations};
use super::processes::{OsProcessTable, ProcessTable};
use crate::programs::{Call, Exit, Group, Program, Stdin};
use crate::services::provider::{CheckStatus, DoctorCheck, Invocation};

/// How long the pane login shell has to find `winter`.
const SHELL_TIMEOUT: Duration = Duration::from_secs(10);
/// How many leaked names the message of check 5 lists.
const LEAKED_LISTED: usize = 8;

/// The nine checks, in order, of the workspace the invocation is for.
pub(super) fn checks(call: &mut Invocation<'_, '_>) -> Vec<DoctorCheck> {
    let loaded = declarations::load(call.files, call.root, call.diagnostics);
    let client = TmuxClient::new(call);
    let mut found = Vec::new();

    // Check 1.
    let tmux = match &client {
        Ok(client) => match client.version() {
            Ok(finished) if finished.exit == Exit::Code(0) => {
                found.push(pass(
                    "tmux binary",
                    Some(String::from_utf8_lossy(&finished.stdout).trim().to_owned()),
                ));
                Some(client)
            }
            _ => {
                found.push(missing_tmux());
                None
            }
        },
        Err(_) => {
            found.push(missing_tmux());
            None
        }
    };

    // Check 2.
    let manifest = manifest(call, loaded.as_ref().ok());
    let manifest_passed = manifest.status == CheckStatus::Pass;
    found.push(manifest);

    let prefix = prefix(call, loaded.as_ref().ok());
    let root = call.files.resolve(call.root).to_string_lossy().into_owned();

    // Check 3.
    found.push(collisions(tmux, manifest_passed, prefix.as_deref(), &root));

    // Check 4.
    if let (Some(client), true, Some(prefix)) = (tmux, manifest_passed, prefix.as_deref()) {
        found.push(default_server(call, client, prefix));
    }

    // Check 5.
    found.push(server_environment_leaks(tmux));

    // Check 6.
    if let Some(hook) = layout_hook(call) {
        found.push(hook);
    }

    // Check 7.
    found.push(login_shell(call));

    // Check 8.
    found.push(process_inspection(call));

    // Check 9.
    found.push(renamed(tmux, prefix.as_deref(), &root));

    found
}

fn check(
    name: &'static str,
    status: CheckStatus,
    message: Option<String>,
    remediation: Option<String>,
) -> DoctorCheck {
    DoctorCheck {
        name,
        status,
        message,
        remediation,
    }
}

fn pass(name: &'static str, message: Option<String>) -> DoctorCheck {
    check(name, CheckStatus::Pass, message, None)
}

fn skipped(name: &'static str, why: &str) -> DoctorCheck {
    check(
        name,
        CheckStatus::Warn,
        Some(format!("skipped: {why}")),
        None,
    )
}

fn missing_tmux() -> DoctorCheck {
    check(
        "tmux binary",
        CheckStatus::Fail,
        Some("tmux not found on PATH".to_owned()),
        Some("install tmux with the system's package manager".to_owned()),
    )
}

/// The prefix of the session names: the loaded `session_prefix`, else the service prefix of the workspace.
fn prefix(call: &Invocation<'_, '_>, loaded: Option<&Declarations>) -> Option<String> {
    loaded
        .and_then(|declarations| declarations.session_prefix.as_deref())
        .into_iter()
        .chain([call.service_prefix])
        .find(|prefix| !prefix.is_empty())
        .map(str::to_owned)
}

fn manifest(call: &Invocation<'_, '_>, loaded: Option<&Declarations>) -> DoctorCheck {
    const NAME: &str = "config.toml manifest";
    let Some(declarations) = loaded else {
        return skipped(NAME, "configuration failed");
    };
    let env = match declarations::env_file(call.files, call.root, declarations) {
        Ok(env) => env,
        Err(error) => return check(NAME, CheckStatus::Fail, Some(error.to_string()), None),
    };
    let violations = declarations::validate(declarations, env.as_deref());
    if violations.is_empty() {
        return pass(NAME, None);
    }
    let listed: Vec<String> = violations.iter().map(ToString::to_string).collect();
    check(
        NAME,
        CheckStatus::Fail,
        Some(format!(
            "{} violation(s): {}",
            listed.len(),
            listed.join("; ")
        )),
        Some(format!(
            "fix {}",
            declarations::config_path(call.root).display()
        )),
    )
}

/// The command that ends the session `name` on `socket`.
fn kill(socket: &str, name: &str) -> String {
    format!("tmux -L {socket} kill-session -t '={name}:'")
}

fn collisions(
    tmux: Option<&TmuxClient<'_>>,
    manifest_passed: bool,
    prefix: Option<&str>,
    root: &str,
) -> DoctorCheck {
    const NAME: &str = "session-name collision";
    let Some(client) = tmux else {
        return skipped(NAME, "tmux not found");
    };
    if !manifest_passed {
        return skipped(NAME, "the config.toml manifest check did not pass");
    }
    let Some(prefix) = prefix else {
        return skipped(NAME, "no session prefix");
    };
    let rows = match client.sessions() {
        Ok(rows) => rows,
        Err(failure) => return skipped(NAME, &failure.message),
    };
    let head = format!("{prefix}-");
    let mut listed = Vec::new();
    let mut names = Vec::new();
    for row in &rows {
        let Some(scope) = row.name.strip_prefix(&head) else {
            continue;
        };
        let by = match classify(&rows, &SessionName::of(&row.name), root, scope) {
            Ownership::Foreign { workspace } if workspace == root => {
                format!("{} (marked for scope `{}`)", row.name, row.scope)
            }
            Ownership::Foreign { workspace } => format!("{} (owned by {workspace})", row.name),
            Ownership::Unmarked => format!("{} (ownership unproven)", row.name),
            Ownership::Owned | Ownership::Absent => continue,
        };
        listed.push(by);
        names.push(row.name.as_str());
    }
    if listed.is_empty() {
        return pass(NAME, None);
    }
    check(
        NAME,
        CheckStatus::Warn,
        Some(format!(
            "sessions this workspace would name are not its own: {}",
            listed.join(", ")
        )),
        Some(format!(
            "set another service_prefix, or stop the sessions once confirmed with {}",
            names
                .iter()
                .map(|name| kill("winter", name))
                .collect::<Vec<_>>()
                .join("; ")
        )),
    )
}

/// Whether `suffix` names the workspace scope or a directory of the root with a child directory holding a `.git`
/// file.
fn is_scope_suffix(call: &Invocation<'_, '_>, suffix: &str) -> bool {
    if suffix == "workspace" {
        return true;
    }
    let directory = call.root.join(suffix);
    if suffix.is_empty() || !call.host.is_dir(&directory) {
        return false;
    }
    call.host.list_dir(&directory).is_ok_and(|children| {
        children.iter().any(|child| {
            let child = directory.join(child);
            call.host.is_dir(&child) && call.host.is_file(&child.join(".git"))
        })
    })
}

fn default_server(call: &Invocation<'_, '_>, client: &TmuxClient<'_>, prefix: &str) -> DoctorCheck {
    const NAME: &str = "default-server sessions";
    let rows = match client.default_sessions() {
        Ok(rows) => rows,
        Err(failure) => return skipped(NAME, &failure.message),
    };
    let head = format!("{prefix}-");
    let names: Vec<&str> = rows
        .iter()
        .filter(|row| {
            row.name
                .strip_prefix(&head)
                .is_some_and(|suffix| is_scope_suffix(call, suffix))
        })
        .map(|row| row.name.as_str())
        .collect();
    if names.is_empty() {
        return pass(NAME, None);
    }
    check(
        NAME,
        CheckStatus::Warn,
        Some(format!(
            "sessions of this workspace are on the default tmux server, where no action reaches them: {}",
            names.join(", ")
        )),
        Some(format!(
            "{}, then run up",
            names
                .iter()
                .map(|name| kill("default", name))
                .collect::<Vec<_>>()
                .join("; ")
        )),
    )
}

fn server_environment_leaks(tmux: Option<&TmuxClient<'_>>) -> DoctorCheck {
    const NAME: &str = "winter server environment";
    let Some(client) = tmux else {
        return check(NAME, CheckStatus::Warn, Some("skipped".to_owned()), None);
    };
    let lines = match client.global_environment() {
        Ok(Some(lines)) => lines,
        Ok(None) => return pass(NAME, None),
        Err(failure) => return skipped(NAME, &failure.message),
    };
    let leaked: BTreeSet<&str> = lines
        .iter()
        .filter_map(|line| line.split_once('='))
        .filter(|(name, value)| {
            !is_kept(name) && *name != "PWD" && !(*name == "PATH" && *value == SERVER_PATH)
        })
        .map(|(name, _)| name)
        .collect();
    if leaked.is_empty() {
        return pass(NAME, None);
    }
    let first: Vec<&str> = leaked.iter().copied().take(LEAKED_LISTED).collect();
    check(
        NAME,
        CheckStatus::Warn,
        Some(format!(
            "{} name(s) leaked into the server environment: {}",
            leaked.len(),
            first.join(", ")
        )),
        Some(
            "expected when ~/.tmux.conf sets them; otherwise stop every scope on the server, confirm \
             `tmux -L winter ls` is empty, then run up"
                .to_owned(),
        ),
    )
}

/// The check of the committed `layout_hook`, when the committed file declares one.
fn layout_hook(call: &Invocation<'_, '_>) -> Option<DoctorCheck> {
    const NAME: &str = "config.toml layout_hook";
    let config = declarations::config_path(call.root);
    let bytes = call.files.read(&config).ok()??;
    let document: toml::Table = toml::from_str(&String::from_utf8(bytes).ok()?).ok()?;
    let hook = document
        .get("layout_hook")?
        .as_str()
        .filter(|hook| !hook.is_empty())?;
    let path = config.parent()?.join(hook);
    Some(if call.host.is_executable(&path) {
        pass(NAME, Some(path.display().to_string()))
    } else if call.host.is_file(&path) {
        check(
            NAME,
            CheckStatus::Warn,
            Some(format!("{} is not executable", path.display())),
            Some(format!("chmod +x {}", path.display())),
        )
    } else {
        check(
            NAME,
            CheckStatus::Warn,
            Some(format!("{} does not exist", path.display())),
            Some("create it or remove the layout_hook key".to_owned()),
        )
    })
}

fn login_shell(call: &Invocation<'_, '_>) -> DoctorCheck {
    const NAME: &str = "pane login shell";
    let shell = call
        .snapshot
        .get("SHELL")
        .map_or_else(|| OsString::from("/bin/sh"), OsStr::to_owned);
    let (env, remove) = server_environment(call.snapshot, call.root);
    let env: Vec<(&OsStr, &OsStr)> = env
        .iter()
        .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
        .collect();
    let remove: Vec<&OsStr> = remove.iter().map(OsString::as_os_str).collect();
    let args = [
        shell.as_os_str(),
        OsStr::new("-l"),
        OsStr::new("-c"),
        OsStr::new("command -v winter"),
    ];
    let outcome = call.programs.run(&Call {
        program: Program::Argv,
        args: &args,
        cwd: call.root,
        timeout: Some(SHELL_TIMEOUT),
        env: &env,
        remove: &remove,
        stdin: Stdin::Null,
        group: Group::Inherit,
        interrupts: None,
    });
    let why = match outcome {
        Ok(finished) if finished.exit == Exit::Code(0) => {
            return pass(
                NAME,
                Some(String::from_utf8_lossy(&finished.stdout).trim().to_owned()),
            );
        }
        Ok(finished) => format!(
            "`{} -l -c 'command -v winter'` ended with exit {}",
            Path::new(&shell).display(),
            finished.exit.number()
        ),
        Err(error) => format!(
            "`{} -l -c 'command -v winter'` could not be run: {error}",
            Path::new(&shell).display()
        ),
    };
    check(
        NAME,
        CheckStatus::Fail,
        Some(format!(
            "{why}: panes cannot run `winter env <scope> --resolve`, so services start without their scope"
        )),
        Some(
            "put the directory holding winter on PATH in the login profile; Winter does not supply it"
                .to_owned(),
        ),
    )
}

fn process_inspection(call: &Invocation<'_, '_>) -> DoctorCheck {
    const NAME: &str = "process inspection";
    let os = call.host.os();
    if os != "linux" {
        return check(
            NAME,
            CheckStatus::Fail,
            Some(format!(
                "recovery is supported on Linux only, and this is {os}: down and restart refuse to signal here"
            )),
            Some(
                "stop the panes' processes by hand, then `tmux -L winter kill-session -t '=<name>:'`"
                    .to_owned(),
            ),
        );
    }
    let table = OsProcessTable::new(call.programs, call.root);
    let pid = std::process::id();
    let probed = table.children(pid).and_then(|_| table.elapsed(pid));
    let why = match probed {
        Ok(Some(_)) => return pass(NAME, Some(os.to_owned())),
        Ok(None) => "ps gave no elapsed seconds for this process".to_owned(),
        Err(error) => error.to_string(),
    };
    check(
        NAME,
        CheckStatus::Fail,
        Some(format!(
            "{why} (on {os}): down and restart cannot verify a stop, and uptime probes read unhealthy here"
        )),
        None,
    )
}

fn renamed(tmux: Option<&TmuxClient<'_>>, prefix: Option<&str>, root: &str) -> DoctorCheck {
    const NAME: &str = "renamed sessions";
    let Some(client) = tmux else {
        return skipped(NAME, "tmux not found");
    };
    let Some(prefix) = prefix else {
        return skipped(NAME, "no session prefix");
    };
    let rows = match client.sessions() {
        Ok(rows) => rows,
        Err(failure) => return skipped(NAME, &failure.message),
    };
    let left: Vec<&SessionRow> = rows
        .iter()
        .filter(|row| row.workspace == root && row.name != format!("{prefix}-{}", row.scope))
        .collect();
    if left.is_empty() {
        return pass(NAME, None);
    }
    let listed: Vec<String> = left
        .iter()
        .map(|row| format!("{} (scope `{}`)", row.name, row.scope))
        .collect();
    check(
        NAME,
        CheckStatus::Warn,
        Some(format!(
            "sessions left from an earlier prefix, which no action reaches: {}",
            listed.join(", ")
        )),
        Some(format!(
            "once confirmed: {}",
            left.iter()
                .map(|row| kill("winter", &row.name))
                .collect::<Vec<_>>()
                .join("; ")
        )),
    )
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use super::*;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::{Interrupts, ProcessEnv};
    use crate::programs::{Finished, RunPrograms};
    use crate::services::host::{MemoryHost, ProviderHost};
    use crate::services::provider::ServiceProvider;
    use crate::services::tmux::Tmux;

    const CONFIG: &str = "/ws/.winter/config/service-tmux/config.toml";
    const SERVICE: &str = "[[service]]\nname = \"web\"\ntarget = \"0.0\"\nscope = \"project\"\n";

    /// One call a program port was given.
    #[derive(Debug, Clone)]
    struct Started {
        args: Vec<String>,
        env: Vec<(String, String)>,
        cwd: PathBuf,
        stdin: Stdin,
        timeout: Option<Duration>,
    }

    impl Started {
        fn line(&self) -> String {
            self.args.join(" ")
        }
    }

    /// A program port that records each call and answers the latest scripted answer whose pattern the call line
    /// holds, else an empty success.
    #[derive(Default)]
    struct Script {
        answers: Vec<(&'static str, io::Result<Finished>)>,
        started: Mutex<Vec<Started>>,
    }

    impl Script {
        fn answering(mut self, pattern: &'static str, finished: Finished) -> Self {
            self.answers.insert(0, (pattern, Ok(finished)));
            self
        }

        fn lines(&self) -> Vec<String> {
            self.started
                .lock()
                .expect("started")
                .iter()
                .map(Started::line)
                .collect()
        }
    }

    impl RunPrograms for Script {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let text = |value: &OsStr| value.to_string_lossy().into_owned();
            let started = Started {
                args: call.args.iter().map(|word| text(word)).collect(),
                env: call.env.iter().map(|(n, v)| (text(n), text(v))).collect(),
                cwd: call.cwd.to_owned(),
                stdin: call.stdin,
                timeout: call.timeout,
            };
            let line = started.line();
            self.started.lock().expect("started").push(started);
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
            exit: Exit::Code(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    fn ended(code: i32, stderr: &str) -> Finished {
        Finished {
            exit: Exit::Code(code),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    fn no_server() -> Finished {
        ended(1, "no server running on /tmp/tmux-1000/winter")
    }

    /// The world a doctor run sees.
    struct World {
        files: MemoryFiles,
        host: MemoryHost,
        env: Vec<(&'static str, &'static str)>,
        service_prefix: &'static str,
    }

    impl World {
        /// A workspace `/ws` with tmux on the `PATH` and a valid committed declaration.
        fn new() -> Self {
            let host = MemoryHost::default();
            host.state
                .lock()
                .expect("state")
                .executable
                .insert("/usr/bin/tmux".into());
            Self {
                files: MemoryFiles::default().with(CONFIG, SERVICE.as_bytes()),
                host,
                env: vec![("PATH", "/usr/bin"), ("SHELL", "/bin/zsh")],
                service_prefix: "acme",
            }
        }

        fn declaring(mut self, text: &str) -> Self {
            self.files = MemoryFiles::default().with(CONFIG, text.as_bytes());
            self
        }

        fn without_tmux(self) -> Self {
            self.host.state.lock().expect("state").executable.clear();
            self
        }

        fn run(&self, programs: &Script) -> Vec<DoctorCheck> {
            let snapshot = ProcessEnv::from_vars(
                self.env
                    .iter()
                    .map(|(name, value)| ((*name).into(), (*value).into())),
            );
            let interrupts = Interrupts::new();
            let mut err = Vec::new();
            let mut diagnostics = Diagnostics {
                err: &mut err,
                log: Log::DEFAULT,
            };
            let mut call = Invocation {
                root: Path::new("/ws"),
                service_prefix: self.service_prefix,
                ports_per_env: 10,
                snapshot: &snapshot,
                files: &self.files,
                host: &self.host,
                programs,
                interrupts: &interrupts,
                diagnostics: &mut diagnostics,
            };
            let provider: &dyn ServiceProvider = &Tmux;
            provider.doctor(&mut call)
        }
    }

    fn find<'a>(checks: &'a [DoctorCheck], name: &str) -> &'a DoctorCheck {
        checks
            .iter()
            .find(|check| check.name == name)
            .unwrap_or_else(|| panic!("no check `{name}` in {checks:?}"))
    }

    fn message(check: &DoctorCheck) -> &str {
        check.message.as_deref().expect("a message")
    }

    fn remediation(check: &DoctorCheck) -> &str {
        check.remediation.as_deref().expect("a remediation")
    }

    fn sessions(rows: &[(&str, &str, &str)]) -> String {
        rows.iter()
            .map(|(name, workspace, scope)| format!("{name}\t{workspace}\t{scope}\n"))
            .collect()
    }

    /// The programs of a healthy machine with a winter server holding `rows`.
    fn healthy(rows: &str) -> Script {
        Script::default()
            .answering("-V", done("tmux 3.4\n"))
            .answering("-L winter list-sessions", done(rows))
            .answering("-L default list-sessions", no_server())
            .answering("show-environment", done("PATH=/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin\nHOME=/home/u\nLC_ALL=C\nPWD=/x\n"))
            .answering("command -v winter", done("/usr/local/bin/winter\n"))
            .answering("etimes=", done("  42\n"))
    }

    const NAMES: [&str; 9] = [
        "tmux binary",
        "config.toml manifest",
        "session-name collision",
        "default-server sessions",
        "winter server environment",
        "config.toml layout_hook",
        "pane login shell",
        "process inspection",
        "renamed sessions",
    ];

    // Check 1.

    #[test]
    fn tmux_binary_passes_with_its_version() {
        let checks = World::new().run(&healthy(""));
        let check = find(&checks, NAMES[0]);
        assert_eq!(check.status, CheckStatus::Pass);
        assert_eq!(message(check), "tmux 3.4");
    }

    #[test]
    fn tmux_binary_fails_when_tmux_is_not_on_the_path() {
        let checks = World::new().without_tmux().run(&healthy(""));
        let check = find(&checks, NAMES[0]);
        assert_eq!(check.status, CheckStatus::Fail);
        assert_eq!(message(check), "tmux not found on PATH");
        assert!(remediation(check).contains("install tmux"));
    }

    #[test]
    fn tmux_binary_fails_when_its_version_does_not_exit_zero() {
        let programs = Script::default().answering("-V", ended(127, "boom"));
        let checks = World::new().run(&programs);
        assert_eq!(find(&checks, NAMES[0]).status, CheckStatus::Fail);
    }

    // Check 2.

    #[test]
    fn manifest_passes_when_valid() {
        let checks = World::new().run(&healthy(""));
        assert_eq!(find(&checks, NAMES[1]).status, CheckStatus::Pass);
    }

    #[test]
    fn a_load_failure_warns_skipped_and_skips_the_collision_check() {
        let checks = World::new().declaring("service = 1").run(&healthy(""));
        let manifest = find(&checks, NAMES[1]);
        assert_eq!(manifest.status, CheckStatus::Warn);
        assert_eq!(message(manifest), "skipped: configuration failed");
        let collision = find(&checks, NAMES[2]);
        assert_eq!(collision.status, CheckStatus::Warn);
        assert!(message(collision).starts_with("skipped"));
        assert!(checks.iter().all(|check| check.name != NAMES[3]));
    }

    #[test]
    fn violations_are_joined_by_a_semicolon() {
        let text = format!(
            "{SERVICE}[[service]]\nname = \"web\"\ntarget = \"0.1\"\nscope = \"project\"\ndepends_on = [\"nope\"]\n"
        );
        let checks = World::new().declaring(&text).run(&healthy(""));
        let manifest = find(&checks, NAMES[1]);
        assert_eq!(manifest.status, CheckStatus::Fail);
        assert!(
            message(manifest).starts_with("2 violation(s): "),
            "{}",
            message(manifest)
        );
        assert!(message(manifest).contains("; "));
        assert_eq!(
            remediation(manifest),
            "fix /ws/.winter/config/service-tmux/config.toml"
        );
    }

    #[test]
    fn an_env_file_that_is_not_utf8_fails_naming_it() {
        let text = format!("env_file = \".env\"\n{SERVICE}");
        let mut world = World::new().declaring(&text);
        world.files = MemoryFiles::default()
            .with(CONFIG, text.as_bytes())
            .with("/ws/.env", &[0xff, 0xfe]);
        let checks = world.run(&healthy(""));
        let manifest = find(&checks, NAMES[1]);
        assert_eq!(manifest.status, CheckStatus::Fail);
        assert!(
            message(manifest).contains("/ws/.env"),
            "{}",
            message(manifest)
        );
    }

    // Check 3.

    #[test]
    fn collisions_are_skipped_without_tmux() {
        let checks = World::new().without_tmux().run(&healthy(""));
        let check = find(&checks, NAMES[2]);
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(message(check).starts_with("skipped"));
    }

    #[test]
    fn collisions_are_skipped_without_a_prefix() {
        let mut world = World::new();
        world.service_prefix = "";
        let checks = world.run(&healthy(""));
        let check = find(&checks, NAMES[2]);
        assert_eq!(message(check), "skipped: no session prefix");
        assert!(checks.iter().all(|check| check.name != NAMES[3]));
    }

    #[test]
    fn collisions_pass_with_no_server() {
        let programs = healthy("").answering("-L winter list-sessions", no_server());
        let checks = World::new().run(&programs);
        assert_eq!(find(&checks, NAMES[2]).status, CheckStatus::Pass);
    }

    #[test]
    fn collisions_list_foreign_with_its_owner_and_unmarked_as_unproven() {
        let rows = sessions(&[
            ("acme-api", "/other", "api"),
            ("acme-db", "", ""),
            ("acme-web", "/ws", "web"),
            ("elsewhere-x", "/other", "x"),
        ]);
        let checks = World::new().run(&healthy(&rows));
        let check = find(&checks, NAMES[2]);
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(
            message(check).contains("acme-api (owned by /other)"),
            "{}",
            message(check)
        );
        assert!(message(check).contains("acme-db (ownership unproven)"));
        assert!(!message(check).contains("acme-web"));
        assert!(!message(check).contains("elsewhere-x"));
        assert!(remediation(check).contains("set another service_prefix"));
        assert!(remediation(check).contains("tmux -L winter kill-session -t '=acme-api:'"));
    }

    #[test]
    fn collisions_pass_when_every_session_is_owned() {
        let rows = sessions(&[("acme-web", "/ws", "web")]);
        let checks = World::new().run(&healthy(&rows));
        assert_eq!(find(&checks, NAMES[2]).status, CheckStatus::Pass);
    }

    // Check 4.

    fn with_scope_directory(world: &World) {
        world
            .host
            .create_dir_all(Path::new("/ws/alpha/winter"), 0o755)
            .expect("dir");
        world
            .host
            .replace(Path::new("/ws/alpha/winter/.git"), b"gitdir: x")
            .expect("git file");
        world
            .host
            .create_dir_all(Path::new("/ws/plain/winter"), 0o755)
            .expect("dir");
    }

    #[test]
    fn default_server_sessions_warn_for_workspace_and_directories_with_a_git_file() {
        let world = World::new();
        with_scope_directory(&world);
        let programs = healthy("").answering(
            "-L default list-sessions",
            done(&sessions(&[
                ("acme-workspace", "", ""),
                ("acme-alpha", "", ""),
                ("acme-plain", "", ""),
                ("acme-nowhere", "", ""),
                ("other-alpha", "", ""),
            ])),
        );
        let checks = world.run(&programs);
        let check = find(&checks, NAMES[3]);
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(
            message(check).contains("acme-workspace, acme-alpha"),
            "{}",
            message(check)
        );
        assert!(!message(check).contains("acme-plain"));
        assert!(!message(check).contains("acme-nowhere"));
        assert!(!message(check).contains("other-alpha"));
        assert!(remediation(check).contains("tmux -L default kill-session -t '=acme-alpha:'"));
        assert!(remediation(check).ends_with("then run up"));
    }

    #[test]
    fn default_server_passes_with_none_or_no_server() {
        let checks = World::new().run(&healthy(""));
        assert_eq!(find(&checks, NAMES[3]).status, CheckStatus::Pass);
        let programs = healthy("").answering(
            "-L default list-sessions",
            done(&sessions(&[("acme-plain", "", "")])),
        );
        let checks = World::new().run(&programs);
        assert_eq!(find(&checks, NAMES[3]).status, CheckStatus::Pass);
    }

    #[test]
    fn default_server_check_is_absent_without_tmux() {
        let checks = World::new().without_tmux().run(&healthy(""));
        assert!(checks.iter().all(|check| check.name != NAMES[3]));
    }

    // Check 5.

    #[test]
    fn environment_check_is_skipped_without_tmux() {
        let checks = World::new().without_tmux().run(&healthy(""));
        let check = find(&checks, NAMES[4]);
        assert_eq!(check.status, CheckStatus::Warn);
        assert_eq!(message(check), "skipped");
    }

    #[test]
    fn environment_check_passes_with_no_server() {
        let programs = healthy("").answering("show-environment", no_server());
        let checks = World::new().run(&programs);
        assert_eq!(find(&checks, NAMES[4]).status, CheckStatus::Pass);
    }

    #[test]
    fn environment_check_passes_when_nothing_leaked() {
        let checks = World::new().run(&healthy(""));
        assert_eq!(find(&checks, NAMES[4]).status, CheckStatus::Pass);
    }

    #[test]
    fn leaked_names_are_sorted_and_the_first_eight_listed() {
        let mut lines = String::from(
            "LC_ALL=C\nPWD=/x\nPATH=/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin\nHOME=/h\n-UNSET_ONE\n",
        );
        for name in ["K", "J", "I", "H", "G", "F", "E", "D", "C", "B"] {
            lines.push_str(&format!("{name}=1\n"));
        }
        let programs = healthy("").answering("show-environment", done(&lines));
        let checks = World::new().run(&programs);
        let check = find(&checks, NAMES[4]);
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(
            message(check).starts_with("10 name(s)"),
            "{}",
            message(check)
        );
        assert!(
            message(check).ends_with("B, C, D, E, F, G, H, I"),
            "{}",
            message(check)
        );
        assert!(remediation(check).contains("~/.tmux.conf"));
    }

    #[test]
    fn a_path_other_than_the_baseline_is_leaked() {
        let programs = healthy("").answering("show-environment", done("PATH=/elsewhere\n"));
        let checks = World::new().run(&programs);
        assert!(message(find(&checks, NAMES[4])).contains("PATH"));
    }

    // Check 6.

    #[test]
    fn layout_hook_check_is_absent_without_the_key() {
        let checks = World::new().run(&healthy(""));
        assert!(checks.iter().all(|check| check.name != NAMES[5]));
    }

    fn hooked() -> World {
        World::new().declaring(&format!("layout_hook = \"hook.sh\"\n{SERVICE}"))
    }

    #[test]
    fn layout_hook_passes_when_executable() {
        let world = hooked();
        let path = Path::new("/ws/.winter/config/service-tmux/hook.sh");
        world
            .host
            .create_dir_all(path.parent().expect("dir"), 0o755)
            .expect("dir");
        world.host.replace(path, b"#!/bin/sh").expect("file");
        world
            .host
            .state
            .lock()
            .expect("state")
            .executable
            .insert(path.into());
        let checks = world.run(&healthy(""));
        assert_eq!(find(&checks, NAMES[5]).status, CheckStatus::Pass);
    }

    #[test]
    fn layout_hook_warns_when_not_executable() {
        let world = hooked();
        let path = Path::new("/ws/.winter/config/service-tmux/hook.sh");
        world
            .host
            .create_dir_all(path.parent().expect("dir"), 0o755)
            .expect("dir");
        world.host.replace(path, b"#!/bin/sh").expect("file");
        let checks = world.run(&healthy(""));
        let check = find(&checks, NAMES[5]);
        assert_eq!(check.status, CheckStatus::Warn);
        assert_eq!(
            remediation(check),
            "chmod +x /ws/.winter/config/service-tmux/hook.sh"
        );
    }

    #[test]
    fn layout_hook_warns_when_absent() {
        let checks = hooked().run(&healthy(""));
        let check = find(&checks, NAMES[5]);
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(remediation(check).contains("create it or remove"));
    }

    // Check 7.

    #[test]
    fn login_shell_passes_with_the_path_found() {
        let programs = healthy("");
        let checks = World::new().run(&programs);
        let check = find(&checks, NAMES[6]);
        assert_eq!(check.status, CheckStatus::Pass);
        assert_eq!(message(check), "/usr/local/bin/winter");
        let started = programs.started.lock().expect("started");
        let call = started
            .iter()
            .find(|call| call.line().contains("command -v winter"))
            .expect("the shell ran");
        assert_eq!(call.args, ["/bin/zsh", "-l", "-c", "command -v winter"]);
        assert_eq!(call.cwd, Path::new("/ws"));
        assert_eq!(call.stdin, Stdin::Null);
        assert_eq!(call.timeout, Some(Duration::from_secs(10)));
        assert!(
            call.env
                .iter()
                .any(|(name, value)| name == "SHELL" && value == "/bin/zsh")
        );
    }

    #[test]
    fn login_shell_defaults_to_bin_sh() {
        let mut world = World::new();
        world.env = vec![("PATH", "/usr/bin")];
        let programs = healthy("");
        world.run(&programs);
        assert!(
            programs
                .lines()
                .contains(&"/bin/sh -l -c command -v winter".to_owned())
        );
    }

    #[test]
    fn login_shell_fails_saying_winter_does_not_supply_it() {
        let programs = healthy("").answering("command -v winter", ended(1, ""));
        let checks = World::new().run(&programs);
        let check = find(&checks, NAMES[6]);
        assert_eq!(check.status, CheckStatus::Fail);
        assert!(message(check).contains("winter env <scope> --resolve"));
        assert!(
            remediation(check).contains("Winter does not supply it")
                || remediation(check).contains("winter does not supply it")
        );
    }

    // Check 8.

    #[test]
    fn process_inspection_passes_with_the_operating_system() {
        let checks = World::new().run(&healthy(""));
        let check = find(&checks, NAMES[7]);
        assert_eq!(check.status, CheckStatus::Pass);
        assert_eq!(message(check), "linux");
    }

    #[test]
    fn process_inspection_fails_off_linux_with_manual_stop_guidance() {
        let world = World::new();
        world.host.state.lock().expect("state").os = "macos";
        let checks = world.run(&healthy(""));
        let check = find(&checks, NAMES[7]);
        assert_eq!(check.status, CheckStatus::Fail);
        assert!(message(check).contains("Linux only"));
        assert!(remediation(check).contains("stop the panes' processes by hand"));
        assert!(remediation(check).contains("kill-session"));
    }

    #[test]
    fn process_inspection_fails_naming_the_program_exit_and_system() {
        let programs = healthy("").answering("pgrep", ended(2, "bad option"));
        let checks = World::new().run(&programs);
        let check = find(&checks, NAMES[7]);
        assert_eq!(check.status, CheckStatus::Fail);
        assert!(
            message(check).contains("pgrep failed (exit 2)"),
            "{}",
            message(check)
        );
        assert!(message(check).contains("linux"));
    }

    // Check 9.

    #[test]
    fn renamed_sessions_warn_with_their_scope() {
        let rows = sessions(&[
            ("old-api", "/ws", "api"),
            ("acme-web", "/ws", "web"),
            ("old-other", "/other", "x"),
        ]);
        let checks = World::new().run(&healthy(&rows));
        let check = find(&checks, NAMES[8]);
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(
            message(check).contains("old-api (scope `api`)"),
            "{}",
            message(check)
        );
        assert!(!message(check).contains("acme-web"));
        assert!(!message(check).contains("old-other"));
        assert!(remediation(check).contains("tmux -L winter kill-session -t '=old-api:'"));
    }

    #[test]
    fn renamed_sessions_pass_with_none_or_no_server() {
        let checks = World::new().run(&healthy(&sessions(&[("acme-web", "/ws", "web")])));
        assert_eq!(find(&checks, NAMES[8]).status, CheckStatus::Pass);
        let checks =
            World::new().run(&healthy("").answering("-L winter list-sessions", no_server()));
        assert_eq!(find(&checks, NAMES[8]).status, CheckStatus::Pass);
    }

    // A full run.

    #[test]
    fn a_full_run_only_reads() {
        let world = hooked();
        let programs = healthy(&sessions(&[("acme-web", "/ws", "web")]));
        let checks = world.run(&programs);

        let names: Vec<&str> = checks.iter().map(|check| check.name).collect();
        assert_eq!(names, NAMES);
        let calls: Vec<String> = programs
            .lines()
            .into_iter()
            .map(|line| line.replace("/usr/bin/tmux ", "tmux "))
            .collect();
        assert_eq!(calls.len(), 8, "{calls:?}");
        assert_eq!(calls[0], "tmux -V");
        assert!(calls[1].starts_with("tmux -L winter list-sessions"));
        assert!(calls[2].starts_with("tmux -L default list-sessions"));
        assert_eq!(calls[3], "tmux -L winter show-environment -g");
        assert_eq!(calls[4], "/bin/zsh -l -c command -v winter");
        assert!(calls[5].starts_with("pgrep -P "));
        assert!(calls[6].starts_with("ps -o etimes= -p "));
        assert!(calls[7].starts_with("tmux -L winter list-sessions"));
        assert!(world.host.state.lock().expect("state").signals.is_empty());
    }
}
