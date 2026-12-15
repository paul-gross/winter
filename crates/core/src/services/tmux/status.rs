//! `status` of the tmux provider, its health probes and ports, and the compile of the pattern of a log probe,
//! which keeps the meaning Python's `re` gives it.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::str::Chars;
use std::time::Duration;

use fancy_regex::Regex;

use super::client::{Ownership, Pane, SessionName, TmuxClient, session_name};
use super::declarations::{self, LogMode, ServiceDecl};
use super::launch::{
    LaunchAction, resolve_mapping, runtime_environment, scope_environment, scope_root,
    service_directory, sources,
};
use super::processes::{OsProcessTable, ProcessTable};
use super::selection::{Selected, declared_in, select_target};
use crate::diagnostics;
use crate::process::ProcessEnv;
use crate::programs::{Call, Exit, Group, Program, Stdin};
use crate::scope_env::{LaunchEnvironment, MANAGED_NAMES, WORKSPACE_SCOPE};
use crate::services::declarations::Health as DeclaredHealth;
use crate::services::declarations::{HealthKind, Part, Port, parts, port_offset, uptime_seconds};
use crate::services::host::Proxies;
use crate::services::provider::{
    EnvStatus, Health, Invocation, ProviderFailure, ServiceStatus, State, StatusDocument, Target,
};

/// The timeout of a url or cmd probe whose service declares none.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// The bytes at the end of a file-mode log that a log probe reads.
pub(crate) const LOG_PROBE_TAIL: u64 = 65_536;

/// The status of the services `target` selects, over the process table of the system.
pub(super) fn status(
    call: &mut Invocation<'_, '_>,
    target: &Target,
    launch: &LaunchEnvironment,
) -> Result<StatusDocument, ProviderFailure> {
    let table = OsProcessTable::new(call.programs, call.root);
    observe(call, target, launch, &table)
}

/// The probe environment of a service: `R` with its resolved `[env]` mapping laid over.
type ProbeEnv = BTreeMap<OsString, OsString>;

fn observe(
    call: &mut Invocation<'_, '_>,
    target: &Target,
    launch: &LaunchEnvironment,
    table: &dyn ProcessTable,
) -> Result<StatusDocument, ProviderFailure> {
    let decls = declarations::load(call.files, call.root, call.diagnostics)
        .map_err(|error| error.failure(call.root))?;
    let scope = target.scope.as_str();
    let declared = declared_in(&decls, scope);
    let selected: Vec<&ServiceDecl> =
        match select_target(scope, declared, target.service.as_deref(), false)? {
            Selected::Whole => declared.iter().collect(),
            Selected::Names(names) => declared
                .iter()
                .filter(|decl| names.contains(&decl.name))
                .collect(),
        };
    let name = session_name(&decls, call, scope)?;
    let client = TmuxClient::new(call)?;
    let ownership = client.ownership(&name, scope)?;
    let panes = match ownership {
        Ownership::Owned => client.panes(&name)?,
        _ => Vec::new(),
    };
    match &ownership {
        Ownership::Foreign { workspace } => {
            let note = format!(
                "warning: session {} belongs to the workspace {workspace}, so nothing of this workspace runs \
                 under it",
                name.as_str()
            );
            diagnostics::notice(call.diagnostics.err, &note);
        }
        Ownership::Unmarked => {
            let note = format!(
                "warning: session {} carries no workspace mark, so its owner is unproven and its services \
                 read unknown",
                name.as_str()
            );
            diagnostics::notice(call.diagnostics.err, &note);
        }
        Ownership::Absent | Ownership::Owned => {}
    }

    let s = scope_environment(call, scope, LaunchAction::Status(launch), &selected)?;
    let mut probe_envs: Vec<Option<ProbeEnv>> = Vec::new();
    for service in &selected {
        probe_envs.push(probe_environment(
            call,
            scope,
            decls.env_file.as_deref(),
            service,
            &s,
        )?);
    }

    let root = scope_root(call.root, scope);
    let base = port_base(&s, scope);
    let mut missing = Vec::new();
    let mut services = Vec::new();
    for (service, probe_env) in selected.iter().zip(&probe_envs) {
        let at = format!("{}.{}", service.target.window, service.target.pane);
        let pane = panes.iter().find(|held| held.target == at);
        let mut children = Vec::new();
        let state = match &ownership {
            Ownership::Owned => match pane {
                Some(pane) => {
                    children = table.children(pane.pid).map_err(|error| {
                        failure(
                            scope,
                            format!(
                                "service '{}': could not read the process table: {error}",
                                service.name
                            ),
                        )
                    })?;
                    if children.is_empty() {
                        State::Stopped
                    } else {
                        State::Running
                    }
                }
                None => {
                    missing.push(format!("{}@{at}", service.name));
                    State::Stopped
                }
            },
            Ownership::Absent | Ownership::Foreign { .. } => State::Stopped,
            Ownership::Unmarked => State::Unknown,
        };
        let health = match &service.health {
            None => Health::Unknown,
            Some(_) if state == State::Unknown => Health::Unknown,
            Some(_) if state != State::Running => Health::Unhealthy,
            Some(health) => {
                let seen = Probing {
                    call,
                    client: &client,
                    table,
                    name: &name,
                    scope,
                    root: &root,
                    service,
                    pane,
                    children: &children,
                    env: probe_env.as_ref(),
                };
                let healthy = seen.run(health)?;
                if call.interrupts.pending() {
                    return Err(interrupted(scope));
                }
                if healthy {
                    Health::Healthy
                } else {
                    Health::Unhealthy
                }
            }
        };
        services.push(ServiceStatus {
            runtime_id: None,
            name: service.name.clone(),
            state,
            health,
            ports: ports(service, base),
            handle: pane
                .filter(|_| ownership == Ownership::Owned)
                .map(|pane| format!("{}:{}", name.as_str(), pane.target)),
            log_path: service.captured().then(|| log_file(&root, service)),
            since: None,
        });
    }
    if !missing.is_empty() {
        let note = format!(
            "warning: session {} is missing the panes of {}; run `winter service down {scope}` and then \
             `winter service up {scope}` to rebuild it",
            name.as_str(),
            missing.join(", ")
        );
        diagnostics::notice(call.diagnostics.err, &note);
    }
    Ok(StatusDocument {
        envs: vec![EnvStatus {
            ownership: match ownership {
                Ownership::Foreign { .. } => {
                    crate::services::provider::ObservationOwnership::Foreign
                }
                Ownership::Unmarked => crate::services::provider::ObservationOwnership::Unverified,
                Ownership::Absent | Ownership::Owned => {
                    crate::services::provider::ObservationOwnership::Normal
                }
            },
            env: scope.to_owned(),
            session: Some(name.as_str().to_owned()),
            port_base: base,
            services,
        }],
    })
}

/// The probe environment of `service`, when it has a mapping or a url or cmd probe: `R` with the resolved
/// mapping laid over. Every source call is shared and defers the interrupt.
fn probe_environment(
    call: &Invocation<'_, '_>,
    scope: &str,
    env_file: Option<&str>,
    service: &ServiceDecl,
    s: &[(String, String)],
) -> Result<Option<ProbeEnv>, ProviderFailure> {
    let probed = matches!(
        service.health.as_ref().map(|health| health.kind),
        Some(HealthKind::Url | HealthKind::Cmd)
    );
    if service.env.is_empty() && !probed {
        return Ok(None);
    }
    let env_file = env_file.filter(|_| sources(scope, service));
    let runtime = runtime_environment(call, scope, service, env_file, s, Some(call.interrupts));
    if call.interrupts.pending() {
        return Err(interrupted(scope));
    }
    let mut runtime = runtime?;
    for (key, value) in resolve_mapping(scope, service, &runtime)? {
        runtime.insert(key.into(), value.into());
    }
    Ok(Some(runtime))
}

/// What one probe reads of the service it probes.
struct Probing<'x, 'a, 'd> {
    call: &'x Invocation<'a, 'd>,
    client: &'x TmuxClient<'a>,
    table: &'x dyn ProcessTable,
    name: &'x SessionName,
    scope: &'x str,
    root: &'x Path,
    service: &'x ServiceDecl,
    pane: Option<&'x Pane>,
    /// The direct children of the pane process.
    children: &'x [u32],
    env: Option<&'x ProbeEnv>,
}

impl Probing<'_, '_, '_> {
    /// Whether the probe reads healthy; an `Err` fails the whole call.
    fn run(&self, health: &DeclaredHealth) -> Result<bool, ProviderFailure> {
        match health.kind {
            HealthKind::Url => Ok(self.url(health)),
            HealthKind::Cmd => Ok(self.cmd(health)),
            HealthKind::Log => self.log(health),
            HealthKind::Uptime => Ok(self.uptime(health)),
        }
    }

    /// The target with each reference replaced from the probe environment; `None` when one has no value.
    fn target(&self, health: &DeclaredHealth) -> Option<String> {
        let env = self.env?;
        let mut text = String::new();
        for part in parts(&health.target) {
            match part {
                Part::Text(piece) => text.push_str(piece),
                Part::Reference(name) => {
                    text.push_str(&env.get(OsStr::new(name))?.to_string_lossy());
                }
            }
        }
        Some(text)
    }

    fn url(&self, health: &DeclaredHealth) -> bool {
        let (Some(timeout), Some(url)) = (timeout(health), self.target(health)) else {
            return false;
        };
        let proxies = proxies(self.call.snapshot);
        matches!(
            self.call.host.http_get(&url, timeout, &proxies),
            Ok(200..=299)
        )
    }

    fn cmd(&self, health: &DeclaredHealth) -> bool {
        let (Some(timeout), Some(line), Some(env)) =
            (timeout(health), self.target(health), self.env)
        else {
            return false;
        };
        let directory = service_directory(self.call.root, self.scope, self.service);
        let words = [OsStr::new("/bin/sh"), OsStr::new("-c"), OsStr::new(&line)];
        let overlay: Vec<(&OsStr, &OsStr)> = env
            .iter()
            .map(|(key, value)| (key.as_os_str(), value.as_os_str()))
            .collect();
        let managed: Vec<&OsStr> = MANAGED_NAMES.iter().map(OsStr::new).collect();
        let started = Call {
            program: Program::Argv,
            args: &words,
            cwd: &directory,
            timeout: Some(timeout),
            env: &overlay,
            remove: &managed,
            stdin: Stdin::Inherit,
            group: Group::Shared,
            interrupts: Some(self.call.interrupts),
        };
        matches!(
            self.call.programs.run(&started),
            Ok(finished) if finished.exit == Exit::Code(0)
        )
    }

    fn log(&self, health: &DeclaredHealth) -> Result<bool, ProviderFailure> {
        let Ok(pattern) = log_pattern(&health.target) else {
            return Ok(false);
        };
        let text = match self.service.log {
            LogMode::Pane => {
                let Some(pane) = self.pane else {
                    return Ok(false);
                };
                self.client
                    .capture(self.name, &pane.target)
                    .map_err(|error| {
                        failure(
                            self.scope,
                            format!("service '{}': {}", self.service.name, error.message),
                        )
                    })?
            }
            LogMode::File => match self.file_tail() {
                Some(text) => text,
                None => return Ok(false),
            },
        };
        Ok(pattern.search(&text))
    }

    /// The last [`LOG_PROBE_TAIL`] bytes of the log file; empty when there is none, `None` when it cannot be read.
    fn file_tail(&self) -> Option<String> {
        let path = PathBuf::from(log_file(self.root, self.service));
        let Some(id) = self.call.host.file_id(&path) else {
            return Some(String::new());
        };
        let offset = id.len.saturating_sub(LOG_PROBE_TAIL);
        let max = usize::try_from(LOG_PROBE_TAIL).unwrap_or(usize::MAX);
        match self.call.host.read_from(&path, offset, max) {
            Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Some(String::new()),
            Err(_) => None,
        }
    }

    fn uptime(&self, health: &DeclaredHealth) -> bool {
        let Some(wanted) =
            uptime_seconds(&health.target).and_then(|seconds| u64::try_from(seconds).ok())
        else {
            return false;
        };
        let mut longest: Option<u64> = None;
        for child in self.children {
            match self.table.elapsed(*child) {
                Ok(Some(elapsed)) => longest = longest.max(Some(elapsed)),
                Ok(None) => {}
                Err(_) => return false,
            }
        }
        longest.is_some_and(|elapsed| elapsed >= wanted)
    }
}

/// The timeout of a url or cmd probe; `None` when the declared one is not a positive, finite number of seconds.
fn timeout(health: &DeclaredHealth) -> Option<Duration> {
    match health.timeout {
        None => Some(PROBE_TIMEOUT),
        Some(seconds) if seconds.is_finite() && seconds > 0.0 => {
            Duration::try_from_secs_f64(seconds).ok()
        }
        Some(_) => None,
    }
}

/// The proxies of `snapshot` as `urllib.request.getproxies_environment` reads them.
fn proxies(snapshot: &ProcessEnv) -> Proxies {
    let mut pairs: Vec<(String, &str)> = snapshot
        .pairs()
        .filter_map(|(name, value)| Some((name.to_str()?.to_owned(), value.to_str()?)))
        .collect();
    pairs.sort();
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in &pairs {
        let lower = name.to_lowercase();
        if let Some(scheme) = lower.strip_suffix("_proxy")
            && !value.is_empty()
        {
            found.insert(scheme.to_owned(), (*value).to_owned());
        }
    }
    if snapshot.get("REQUEST_METHOD").is_some() {
        found.remove("http");
    }
    for (name, value) in &pairs {
        if let Some(scheme) = name.strip_suffix("_proxy") {
            if value.is_empty() {
                found.remove(scheme);
            } else {
                found.insert(scheme.to_owned(), (*value).to_owned());
            }
        }
    }
    let no_proxy = found.remove("no");
    Proxies {
        by_scheme: found.into_iter().collect(),
        no_proxy,
    }
}

/// `WINTER_PORT_BASE` of `s` for a feature scope, `WINTER_WORKSPACE_PORT_BASE` for the workspace; `None` when
/// absent or not a decimal integer.
fn port_base(s: &[(String, String)], scope: &str) -> Option<i64> {
    let key = if scope == WORKSPACE_SCOPE {
        "WINTER_WORKSPACE_PORT_BASE"
    } else {
        "WINTER_PORT_BASE"
    };
    let (_, value) = s.iter().rev().find(|(held, _)| held == key)?;
    value.parse().ok()
}

/// The port `service` declares, when it names one in `1..=65535`.
pub(super) fn ports(service: &ServiceDecl, base: Option<i64>) -> Vec<u16> {
    let port = match service.port.as_ref() {
        None => None,
        Some(Port::Literal(port)) => Some(*port),
        Some(Port::Expression(expression)) => base
            .zip(port_offset(expression))
            .and_then(|(base, offset)| base.checked_add(offset)),
    };
    port.and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0)
        .into_iter()
        .collect()
}

/// `<scope root>/.winter/logs/<name>.log`.
fn log_file(root: &Path, service: &ServiceDecl) -> String {
    root.join(".winter")
        .join("logs")
        .join(format!("{}.log", service.name))
        .to_string_lossy()
        .into_owned()
}

fn failure(scope: &str, message: String) -> ProviderFailure {
    ProviderFailure {
        kind: crate::services::provider::ProviderFailureKind::Other,
        exit: 1,
        message: format!("{scope}: {message}"),
    }
}

fn interrupted(scope: &str) -> ProviderFailure {
    failure(scope, "interrupted".to_owned())
}

/// The compiled pattern of a log probe.
#[derive(Debug)]
pub struct LogPattern {
    regex: Regex,
}

impl LogPattern {
    /// Whether the pattern occurs anywhere in `text`. A search abandoned at its backtrack limit finds nothing.
    #[must_use]
    pub fn search(&self, text: &str) -> bool {
        self.regex.is_match(text).unwrap_or(false)
    }
}

/// Why the pattern of a log probe is refused.
#[derive(Debug, thiserror::Error)]
pub enum LogPatternError {
    /// One of the flags `a`, `L`, and `u`.
    #[error("the inline flag `{flag}` is not supported")]
    Flag {
        /// The refused flag.
        flag: char,
    },
    /// A global flag group that removes a flag or does not start the pattern.
    #[error("the global flags `{group}` must start the pattern and cannot remove a flag")]
    GlobalFlags {
        /// The refused group.
        group: String,
    },
    /// An escape Python does not define, or one cut short.
    #[error("bad escape `\\{letter}`")]
    Escape {
        /// The character after the backslash.
        letter: char,
    },
    /// A `(?` group Python does not define, or one cut short.
    #[error("unknown group `{group}`")]
    Group {
        /// The start of the refused group.
        group: String,
    },
    /// A condition that tests the group it is written in, which Python counts as unmatched and `fancy-regex` as
    /// matched.
    #[error("a condition cannot test the group `{group}` that encloses it")]
    OpenGroup {
        /// The number or the name the condition gives.
        group: String,
    },
    /// A quantifier that follows another, or that starts the pattern, a group, or an alternative.
    #[error("the quantifier `{quantifier}` has nothing to repeat or repeats a repeat")]
    Repeat {
        /// The first character of the refused quantifier.
        quantifier: char,
    },
    /// The translated pattern does not compile.
    #[error("the pattern does not compile: {message}")]
    Refused {
        /// The refusal of the regular expression engine.
        message: String,
    },
}

/// Compiles the target of a log probe, read as a pattern of Python's `re`.
///
/// # Errors
///
/// A [`LogPatternError`] when the pattern has no equivalent that keeps its meaning.
pub fn log_pattern(target: &str) -> Result<LogPattern, LogPatternError> {
    let translated = Translation::of(target)?;
    match Regex::new(&translated) {
        Ok(regex) => Ok(LogPattern { regex }),
        Err(refusal) => Err(LogPatternError::Refused {
            message: refusal.to_string(),
        }),
    }
}

/// The inline flags that change how the pattern itself is read.
#[derive(Clone, Copy, Default)]
struct Flags {
    multiline: bool,
    verbose: bool,
}

impl Flags {
    /// These flags after `letters`, those following a `-` removed.
    fn with(mut self, letters: &str) -> Self {
        let mut set = true;
        for letter in letters.chars() {
            match letter {
                '-' => set = false,
                'm' => self.multiline = set,
                'x' => self.verbose = set,
                _ => {}
            }
        }
        self
    }
}

/// A group that is still open.
struct Open {
    /// The flags to restore as the group closes.
    flags: Flags,
    /// The number and the name of the group, when it captures.
    capture: Option<(u32, Option<String>)>,
}

/// One pass over a pattern, from Python's dialect to that of `fancy-regex`.
struct Translation<'a> {
    rest: Peekable<Chars<'a>>,
    out: String,
    flags: Flags,
    /// The open groups, the innermost last.
    open: Vec<Open>,
    /// The number of capturing groups read.
    captures: u32,
    /// Whether a quantifier may come next: not at the start of the pattern, of a group, or of an alternative,
    /// and not after a quantifier. Comments and the blanks of verbose mode leave it as it is.
    repeatable: bool,
    /// Whether nothing but comments and global flags has been read.
    at_start: bool,
}

impl<'a> Translation<'a> {
    fn of(pattern: &'a str) -> Result<String, LogPatternError> {
        let mut translation = Translation {
            rest: pattern.chars().peekable(),
            out: String::with_capacity(pattern.len()),
            flags: Flags::default(),
            open: Vec::new(),
            captures: 0,
            repeatable: false,
            at_start: true,
        };
        while let Some(next) = translation.rest.next() {
            translation.token(next)?;
        }
        Ok(translation.out)
    }

    fn token(&mut self, next: char) -> Result<(), LogPatternError> {
        if self.flags.verbose && matches!(next, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c') {
            // `fancy-regex` reads a vertical tab and a form feed as literals, so every blank is written as a space.
            self.out.push(' ');
            return Ok(());
        }
        if self.flags.verbose && next == '#' {
            return self.line_comment();
        }
        if next == '(' {
            return self.group();
        }
        self.at_start = false;
        match next {
            '*' | '+' | '?' => {
                self.repeat(next)?;
                self.out.push(next);
                self.repeat_mode();
                return Ok(());
            }
            '{' => return self.brace(),
            '|' => {
                self.out.push(next);
                self.repeatable = false;
                return Ok(());
            }
            '\\' => self.escape()?,
            '[' => self.class()?,
            '$' if !self.flags.multiline => self.out.push_str(r"(?=\n?\z)"),
            ')' => {
                if let Some(group) = self.open.pop() {
                    self.flags = group.flags;
                }
                self.out.push(next);
            }
            _ => self.out.push(next),
        }
        self.repeatable = true;
        Ok(())
    }

    /// Takes the quantifier that starts with `quantifier`. Python refuses one with nothing to repeat, which
    /// `fancy-regex` would read as the start of a group's kind or as the mode of the quantifier before it.
    fn repeat(&mut self, quantifier: char) -> Result<(), LogPatternError> {
        if !self.repeatable {
            return Err(LogPatternError::Repeat { quantifier });
        }
        self.repeatable = false;
        Ok(())
    }

    /// Copies the lazy or possessive mark, which belongs to a quantifier only when nothing parts them.
    fn repeat_mode(&mut self) {
        self.out
            .extend(self.rest.next_if(|next| matches!(next, '?' | '+')));
    }

    /// Copies a `#` comment of verbose mode through the newline that ends it.
    fn line_comment(&mut self) -> Result<(), LogPatternError> {
        self.out.push('#');
        while let Some(next) = self.rest.next() {
            if next == '\\' {
                match self.rest.next() {
                    // The comment goes on past an escaped newline, which `fancy-regex` would end it at.
                    Some('\n') => {}
                    Some(escaped) => self.out.extend([next, escaped]),
                    None => return Err(LogPatternError::Escape { letter: next }),
                }
                continue;
            }
            self.out.push(next);
            if next == '\n' {
                break;
            }
        }
        Ok(())
    }

    /// Copies a `(?#` comment, whose `(?` is already written, through its first unescaped `)`.
    fn group_comment(&mut self) {
        while let Some(next) = self.rest.next() {
            self.out.push(next);
            match next {
                '\\' => self.out.extend(self.rest.next()),
                ')' => break,
                _ => {}
            }
        }
    }

    /// Reads what follows a `(`.
    fn group(&mut self) -> Result<(), LogPatternError> {
        if self.rest.next_if_eq(&'?').is_none() {
            self.capture("(", None);
            return Ok(());
        }
        let Some(kind) = self.rest.next() else {
            return Err(unknown_group("(?"));
        };
        match kind {
            ':' | '=' | '!' | '>' => self.open(&format!("(?{kind}"), self.flags),
            '#' => {
                self.out.push_str("(?#");
                self.group_comment();
            }
            '<' => match self.rest.next_if(|next| matches!(next, '=' | '!')) {
                Some(look) => self.open(&format!("(?<{look}"), self.flags),
                None => return Err(unknown_group("(?<")),
            },
            'P' => match self.rest.next() {
                Some('<') => self.named_group()?,
                Some('=') => self.named_backreference()?,
                _ => return Err(unknown_group("(?P")),
            },
            '(' => self.conditional()?,
            first if first.is_ascii_alphabetic() || first == '-' => self.flag_group(first)?,
            other => return Err(unknown_group(&format!("(?{other}"))),
        }
        Ok(())
    }

    /// Writes the opener of a group inside which `flags` are in effect.
    fn open(&mut self, opener: &str, flags: Flags) {
        self.at_start = false;
        self.repeatable = false;
        self.out.push_str(opener);
        self.open.push(Open {
            flags: self.flags,
            capture: None,
        });
        self.flags = flags;
    }

    /// Writes the opener of the next capturing group.
    fn capture(&mut self, opener: &str, name: Option<String>) {
        self.open(opener, self.flags);
        self.captures += 1;
        if let Some(group) = self.open.last_mut() {
            group.capture = Some((self.captures, name));
        }
    }

    /// Reads `name>` after `(?P<`.
    fn named_group(&mut self) -> Result<(), LogPatternError> {
        let mut name = String::new();
        while let Some(next) = self.rest.next_if(|next| in_a_name(*next)) {
            name.push(next);
        }
        if !is_name(&name) || self.rest.next_if_eq(&'>').is_none() {
            return Err(unknown_group(&format!("(?P<{name}")));
        }
        self.capture(&format!("(?P<{name}>"), Some(name));
        Ok(())
    }

    /// Whether `group`, a number or a name, is a group still open.
    fn is_open(&self, group: &str) -> bool {
        self.open
            .iter()
            .filter_map(|open| open.capture.as_ref())
            .any(|(number, name)| name.as_deref() == Some(group) || number.to_string() == group)
    }

    /// Reads `group)` after `(?(`, the group by its name or its number.
    fn conditional(&mut self) -> Result<(), LogPatternError> {
        let mut condition = String::new();
        let closed = loop {
            match self.rest.next() {
                Some(')') => break true,
                Some(next) => condition.push(next),
                None => break false,
            }
        };
        let number = condition.chars().all(|next| next.is_ascii_digit());
        let group = if number {
            let number = condition.parse::<u32>().ok().filter(|number| *number > 0);
            number.map(|number| number.to_string())
        } else {
            is_name(&condition).then(|| condition.clone())
        };
        let Some(group) = group.filter(|_| closed) else {
            return Err(unknown_group(&format!("(?({condition}")));
        };
        if self.is_open(&group) {
            return Err(LogPatternError::OpenGroup { group });
        }
        // `fancy-regex` reads a bare name as an expression to match, not as a group.
        let reference = if number { group } else { format!("<{group}>") };
        // The `)` that ends the condition does not close the group. The empty lookahead keeps `fancy-regex`
        // from reading a conditional with empty branches as a test of the group.
        self.open(&format!("(?({reference})(?=)"), self.flags);
        Ok(())
    }

    /// Reads `name)` after `(?P=`.
    fn named_backreference(&mut self) -> Result<(), LogPatternError> {
        self.at_start = false;
        self.repeatable = true;
        let mut name = String::new();
        while let Some(next) = self.rest.next_if(|next| in_a_name(*next)) {
            name.push(next);
        }
        if !is_name(&name) || self.rest.next_if_eq(&')').is_none() {
            return Err(unknown_group(&format!("(?P={name}")));
        }
        self.out.push_str(&format!(r"\k<{name}>"));
        Ok(())
    }

    /// Reads a group of inline flags, global or scoped, whose first letter is `first`.
    fn flag_group(&mut self, first: char) -> Result<(), LogPatternError> {
        let mut letters = String::from(first);
        while let Some(next) = self
            .rest
            .next_if(|next| next.is_ascii_alphabetic() || *next == '-')
        {
            letters.push(next);
        }
        if !letters.chars().all(|letter| "aLuimsx-".contains(letter)) {
            return Err(unknown_group(&format!("(?{letters}")));
        }
        if let Some(flag) = letters.chars().find(|letter| "aLu".contains(*letter)) {
            return Err(LogPatternError::Flag { flag });
        }
        match self.rest.next() {
            Some(':') => self.open(&format!("(?{letters}:"), self.flags.with(&letters)),
            Some(')') => {
                let group = format!("(?{letters})");
                if !self.at_start || letters.contains('-') {
                    return Err(LogPatternError::GlobalFlags { group });
                }
                self.flags = self.flags.with(&letters);
                self.out.push_str(&group);
            }
            _ => return Err(unknown_group(&format!("(?{letters}"))),
        }
        Ok(())
    }

    /// Reads an escape outside a class.
    fn escape(&mut self) -> Result<(), LogPatternError> {
        match self.rest.next() {
            // `fancy-regex` reads these two as word boundaries.
            Some(literal @ ('<' | '>')) => self.out.push(literal),
            Some('Z') => self.out.push_str(r"\z"),
            Some(digit) if digit.is_ascii_digit() => self.numeric_escape(digit)?,
            Some(letter) if letter.is_ascii_alphabetic() => {
                let escape = self.letter_escape(letter, "AbBdDsSwWzafnrtvxuUN")?;
                self.out.push_str(&escape);
            }
            other => {
                self.out.push('\\');
                self.out.extend(other);
            }
        }
        Ok(())
    }

    /// Reads an escape outside a class that starts with a digit: as Python does, a character code after a `0` or
    /// as three octal digits, and otherwise a reference to a group of one or two digits.
    fn numeric_escape(&mut self, first: char) -> Result<(), LogPatternError> {
        if first == '0' {
            let code = self.octal_code(first)?;
            self.out.push_str(&code);
            return Ok(());
        }
        let mut number = String::from(first);
        if let Some(second) = self.rest.next_if(char::is_ascii_digit) {
            number.push(second);
            if is_octal(first)
                && is_octal(second)
                && let Some(third) = self.rest.next_if(|next| is_octal(*next))
            {
                number.push(third);
                self.out.push_str(&character_code(&number, first)?);
                return Ok(());
            }
        }
        // A digit that follows is a literal, which `fancy-regex` would read into the reference.
        if self.rest.peek().is_some_and(char::is_ascii_digit) {
            self.out.push_str(&format!(r"(?:\{number})"));
        } else {
            self.out.push('\\');
            self.out.push_str(&number);
        }
        Ok(())
    }

    /// The character whose code is `first` and up to two more octal digits.
    fn octal_code(&mut self, first: char) -> Result<String, LogPatternError> {
        let mut digits = String::from(first);
        while digits.len() < 3 {
            let Some(digit) = self.rest.next_if(|next| is_octal(*next)) else {
                break;
            };
            digits.push(digit);
        }
        character_code(&digits, first)
    }

    /// The escape of `letter`, one of `known`, with the digits of a character code.
    fn letter_escape(&mut self, letter: char, known: &str) -> Result<String, LogPatternError> {
        let refused = LogPatternError::Escape { letter };
        if !known.contains(letter) {
            return Err(refused);
        }
        let digits = match letter {
            'x' => 2,
            'u' => 4,
            'U' => 8,
            _ => 0,
        };
        let mut escape = format!("\\{letter}");
        for _ in 0..digits {
            match self.rest.next_if(char::is_ascii_hexdigit) {
                Some(digit) => escape.push(digit),
                None => return Err(refused),
            }
        }
        Ok(escape)
    }

    /// Reads a class after its `[`, by Python's grammar: members and ranges, none of them a set operation.
    fn class(&mut self) -> Result<(), LogPatternError> {
        self.out.push('[');
        if self.rest.next_if_eq(&'^').is_some() {
            self.out.push('^');
        }
        let mut first = true;
        while let Some(next) = self.rest.next() {
            if next == ']' && !first {
                self.out.push(']');
                break;
            }
            first = false;
            let member = self.member(next)?;
            self.out.push_str(&member);
            if self.rest.next_if_eq(&'-').is_some() {
                match self.rest.next() {
                    Some(']') => {
                        self.out.push_str(r"\-]");
                        break;
                    }
                    Some(end) => {
                        let end = self.member(end)?;
                        self.out.push('-');
                        self.out.push_str(&end);
                    }
                    None => self.out.push('-'),
                }
            }
        }
        Ok(())
    }

    /// One member of a class, written so that it stands for itself.
    fn member(&mut self, next: char) -> Result<String, LogPatternError> {
        Ok(match next {
            '\\' => match self.rest.next() {
                Some(letter) if letter.is_ascii_alphabetic() => {
                    self.letter_escape(letter, "bdDsSwWafnrtvxuUN")?
                }
                // A class holds no reference: every digit escape in it is a character code.
                Some(digit) if is_octal(digit) => self.octal_code(digit)?,
                Some(digit) if digit.is_ascii_digit() => {
                    return Err(LogPatternError::Escape { letter: digit });
                }
                other => std::iter::once('\\').chain(other).collect(),
            },
            '[' | ']' | '&' | '~' | '-' => format!("\\{next}"),
            _ => next.to_string(),
        })
    }

    /// Reads a `{`, which opens a quantifier only as `{m}`, `{m,}`, `{,n}`, `{m,n}`, or `{,}`.
    fn brace(&mut self) -> Result<(), LogPatternError> {
        let mut ahead = self.rest.clone();
        let mut body = String::new();
        let closed = loop {
            match ahead.next() {
                Some('}') => break true,
                Some(next) if next.is_ascii_digit() || (next == ',' && !body.contains(',')) => {
                    body.push(next);
                }
                _ => break false,
            }
        };
        if !closed || body.is_empty() {
            self.out.push_str(r"\{");
            self.repeatable = true;
            return Ok(());
        }
        self.repeat('{')?;
        self.rest = ahead;
        self.out.push('{');
        if body.starts_with(',') {
            self.out.push('0');
        }
        self.out.push_str(&body);
        self.out.push('}');
        self.repeat_mode();
        Ok(())
    }
}

fn is_octal(digit: char) -> bool {
    digit.is_digit(8)
}

/// The escape of the character with the octal code `digits`, which Python bounds at `377`.
fn character_code(digits: &str, first: char) -> Result<String, LogPatternError> {
    match u8::from_str_radix(digits, 8) {
        Ok(code) => Ok(format!(r"\x{{{code:x}}}")),
        Err(_) => Err(LogPatternError::Escape { letter: first }),
    }
}

fn in_a_name(next: char) -> bool {
    next == '_' || next.is_alphanumeric()
}

fn is_name(name: &str) -> bool {
    name.starts_with(|first: char| !first.is_numeric()) && name.chars().all(in_a_name)
}

fn unknown_group(group: &str) -> LogPatternError {
    LogPatternError::Group {
        group: group.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{LogPatternError, log_pattern};

    #[track_caller]
    fn assert_search(pattern: &str, found: &[&str], missed: &[&str]) {
        let compiled = log_pattern(pattern).unwrap_or_else(|error| panic!("{pattern:?}: {error}"));
        for text in found {
            assert!(compiled.search(text), "{pattern:?} should find in {text:?}");
        }
        for text in missed {
            assert!(!compiled.search(text), "{pattern:?} should miss {text:?}");
        }
    }

    #[track_caller]
    fn refusal(pattern: &str) -> LogPatternError {
        log_pattern(pattern).expect_err(pattern)
    }

    #[track_caller]
    fn assert_refused(pattern: &str, cause: &str) {
        assert_eq!(refusal(pattern).to_string(), cause, "{pattern:?}");
    }

    #[test]
    fn dollar_also_matches_before_a_final_newline() {
        assert_search(
            "ready$",
            &["ready", "ready\n"],
            &["ready\nmore", "ready\n\n"],
        );
        assert_search("(?m)ready$", &["ready\nmore"], &["readymore"]);
        assert_search(r"a\$", &["a$b"], &["a"]);
        assert_search("[$]", &["$"], &["a"]);
    }

    #[test]
    fn end_of_text_escapes_match_only_at_the_end() {
        assert_search(r"done\Z", &["done", "all done"], &["done\n", "done more"]);
        assert_search(r"done\z", &["done"], &["done\n"]);
    }

    #[test]
    fn multiline_is_followed_into_and_out_of_scoped_groups() {
        assert_search("(?m:a$)", &["a\nb"], &[]);
        assert_search("(?m:x)a$", &["xa\n"], &["xa\nb"]);
        assert_search("(?m:(?-m:a$))", &["a\n"], &["a\nb"]);
        assert_search("(?m)(?-m:a$)", &["a\n"], &["a\nb"]);
        assert_search("(?m)(?:a$)", &["a\nb"], &[]);
        assert_search("(?i)(?m)a$", &["A\nb"], &[]);
        assert_search("(?#c)(?m)a$", &["a\nb"], &[]);
        assert_search("(?x) # c\n (?m)a$", &["a\nb"], &[]);
        assert_search("(a)(?(1)b|c)$", &["ab\n"], &["ab\nmore"]);
    }

    #[test]
    fn named_backreferences_and_open_minimums_are_respelled() {
        assert_search("(?P<w>a)(?P=w)", &["aa"], &["a"]);
        assert_search("a{,2}b", &["b", "aab"], &["a"]);
        assert_search("^a{,2}b", &["aab"], &["aaab"]);
        assert_search("^a{,}b$", &["b", "aaaab"], &["a{,}b"]);
        assert_search("^a{2}b{1,}c{1,2}$", &["aabbbcc"], &["abc"]);
    }

    #[test]
    fn a_brace_that_starts_no_quantifier_is_literal() {
        for literal in ["a{x", "a{", "a{}", "a{1", "a{1,2,3}", "a{ 2}", "a{-1}"] {
            assert_search(literal, &[literal], &["a"]);
        }
        assert_search(r"a\b{start}", &["a{start}"], &["a"]);
    }

    #[test]
    fn class_members_are_literals() {
        assert_search("[[]", &["["], &["a"]);
        assert_search("[a&&b]", &["&", "a", "b"], &["c"]);
        assert_search("[a~~b]", &["~"], &["c"]);
        assert_search("^[+--]$", &["+", ",", "-"], &["."]);
        assert_search("^[a-c-e]$", &["b", "-", "e"], &["d"]);
        assert_search("^[a-]$", &["a", "-"], &["b"]);
        assert_search("^[]a]$", &["]", "a"], &["b"]);
        assert_search("^[^]a]$", &["b"], &["]", "a"]);
        assert_search("^[[:alpha:]]$", &[":]", "a]"], &["b"]);
        assert_search(r"^[\]\[\x41-\x43]$", &["]", "[", "B"], &["D"]);
        assert_search("^[{,2}$]$", &["{", "$", ","], &["0"]);
    }

    #[test]
    fn the_unchanged_constructs_keep_their_meaning() {
        assert_search("(?i)READY", &["ready"], &["read"]);
        assert_search("(?s)a.b", &["a\nb"], &["ab"]);
        assert_search(r"\d", &["\u{663}"], &["x"]);
        assert_search(r"^\w\s\b", &["\u{e9} x"], &["- x"]);
        assert_search("port", &["the port is open"], &["pot"]);
        for pattern in [r"(a)\1", "(?=x)", "(?!x)", "(?<=a)b", "(?<!a)b", "(?>a)"] {
            assert!(log_pattern(pattern).is_ok(), "{pattern:?}");
        }
    }

    #[test]
    fn comments_open_no_class_and_set_no_flag() {
        assert_search("(?#[)a$", &["a\n"], &["a\nb"]);
        assert_search(r"(?#\)[)a$", &["a\n"], &["a\nb"]);
        assert_search("(?x)a$ # (?u) [", &["a\n"], &["a\nb"]);
        assert_search("(?x)# [\na$", &["a\n"], &["a\nb"]);
        assert_search("(?x:a # [\n)$", &["a\n"], &["a\nb"]);
        assert_search("a#$", &["a#\n"], &["a"]);
    }

    #[test]
    fn verbose_mode_skips_every_whitespace_python_skips() {
        for space in [' ', '\t', '\n', '\r', '\x0b', '\x0c'] {
            assert_search(&format!("(?x)a{space}b"), &["ab"], &[&format!("a{space}b")]);
            assert_search(&format!("(?x)^a{space}{{2}}$"), &["aa"], &["a"]);
            assert_search(&format!("(?x)^[{space}]$"), &[&space.to_string()], &["a"]);
        }
        assert_search("a\x0bb", &["a\x0bb"], &["ab"]);
    }

    #[test]
    fn a_verbose_comment_goes_on_past_an_escaped_newline() {
        assert_search("(?x)^a#\\\nb", &["a", "ac"], &["b"]);
        assert_search("(?x)^a#\\\nb\nc$", &["ac"], &["abc"]);
        assert_search("(?x)^a#\\\\\nb$", &["ab"], &["a"]);
        assert_refused("(?x)a#\\", r"bad escape `\\`");
    }

    #[test]
    fn a_condition_names_a_group() {
        for pattern in [
            "^(?P<n>a)?(?(n)b|c)$",
            "^(a)?(?(1)b|c)$",
            "^(a)?(?(01)b|c)$",
        ] {
            assert_search(pattern, &["ab", "c"], &["nb", "b", "a"]);
        }
        for (pattern, group) in [
            ("(a)(?(0)b)", "(?(0"),
            ("(a)(?((?=a))b)", "(?((?=a"),
            ("(a)(?(+1)b)", "(?(+1"),
            ("(a)(?()b)", "(?("),
            ("(a)(?(1", "(?(1"),
        ] {
            assert_refused(pattern, &format!("unknown group `{group}`"));
        }
    }

    #[test]
    fn a_condition_cannot_test_the_group_around_it() {
        for (pattern, group) in [
            ("^(a(?(1)b|c))$", "1"),
            ("^(?P<n>a(?(n)b|c))$", "n"),
            ("(x)((?:(?(2)b)))", "2"),
            ("(?P<n>a(?(1)b))", "1"),
        ] {
            assert_refused(
                pattern,
                &format!("a condition cannot test the group `{group}` that encloses it"),
            );
        }
        assert_search("^((a)(?(2)b|c))$", &["ab"], &["ac"]);
        assert_search("^(?:(a)(?(1)b|c))$", &["ab"], &["ac"]);
    }

    #[test]
    fn a_quantifier_with_nothing_to_repeat_is_refused() {
        for (pattern, quantifier) in [
            ("(?x)( ?u:a)", '?'),
            ("(?x)( ?-i)", '?'),
            ("(?x)( ?<w>a)", '?'),
            ("(?x)( ?m:a$)", '?'),
            ("(?x)(#c\n?:a)", '?'),
            ("((?#c)?:a)", '?'),
            ("(?x)a+ ?b", '?'),
            ("a+(?#c)?b", '?'),
            ("(?x)a{2} +", '+'),
            ("a**", '*'),
            ("a*??", '?'),
            ("a{2}{3}", '{'),
            ("*a", '*'),
            ("a|+", '+'),
            ("(?:{2})", '{'),
            ("(?P<n>?a)", '?'),
            ("(?i)*", '*'),
            ("(a)(?(1)*)", '*'),
        ] {
            assert_refused(
                pattern,
                &format!("the quantifier `{quantifier}` has nothing to repeat or repeats a repeat"),
            );
        }
        for pattern in [
            "^a+?$",
            "^a*+$",
            "^a??a$",
            "^a{1,}?$",
            "^(?:a)+$",
            "^(?P<n>a)+$",
            "^(?P<n>a)(?P=n)*$",
            "(?x)^a +$",
            "(?x)^a # c\n +$",
            "^a(?#c)+$",
            "(?x)^(?: a | b ) +$",
        ] {
            assert_search(pattern, &["a"], &["c"]);
        }
        assert_search("^a{+$", &["a{", "a{{"], &["a"]);
    }

    #[test]
    fn a_condition_with_empty_branches_always_matches() {
        for pattern in ["^(a)?(?(1))$", "^(a)?(?(1)|)$", "^(?P<n>a)?(?(n)(?#c))$"] {
            assert_search(pattern, &["", "a"], &["b"]);
        }
        assert_search("^(a)?(?(1)|c)$", &["a", "c"], &["", "ac"]);
        assert_search("^(a)?(?(1)b)$", &["ab", ""], &["a", "b"]);
    }

    #[test]
    fn digit_escapes_are_read_as_codes_or_references_as_python_reads_them() {
        assert_search(r"(a)\01", &["a\x01"], &["aa"]);
        assert_search(r"(a)\001", &["a\x01"], &["aa"]);
        assert_search(r"^\0\0128$", &["\x00\n8"], &["\x00128"]);
        assert_search(r"^\101\1011$", &["AA1"], &["A"]);
        assert_search(r"^[\1][\0][\101-\103]$", &["\x01\0B"], &["10B"]);
        assert_search(
            r"^(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)\108$",
            &["abcdefghijj8"],
            &["abcdefghija08"],
        );
        for (pattern, digit) in [(r"\400", '4'), (r"[\777]", '7'), (r"[\8]", '8')] {
            assert_refused(pattern, &format!(r"bad escape `\{digit}`"));
        }
    }

    #[test]
    fn every_escape_python_defines_is_accepted_outside_a_class() {
        for (pattern, text) in [
            (r"\Aa", "a"),
            (r"a\b", "a "),
            (r"a\Bb", "ab"),
            (r"\d", "1"),
            (r"\D", "a"),
            (r"\s", " "),
            (r"\S", "a"),
            (r"\w", "a"),
            (r"\W", "-"),
            (r"a\Z", "a"),
            (r"a\z", "a"),
            (r"\a", "\x07"),
            (r"\f", "\x0c"),
            (r"\n", "\n"),
            (r"\r", "\r"),
            (r"\t", "\t"),
            (r"\v", "\x0b"),
            (r"\x41", "A"),
            (r"\u00e9", "\u{e9}"),
            (r"\U0001F600", "\u{1f600}"),
        ] {
            assert_search(pattern, &[text], &[""]);
        }
    }

    #[test]
    fn every_escape_python_defines_is_accepted_in_a_class() {
        for (escape, found, missed) in [
            (r"\b", "\x08", "b"),
            (r"\d", "1", "d"),
            (r"\D", "D", "1"),
            (r"\s", " ", "s"),
            (r"\S", "S", " "),
            (r"\w", "a", "-"),
            (r"\W", "-", "W"),
            (r"\a", "\x07", "a"),
            (r"\f", "\x0c", "f"),
            (r"\n", "\n", "n"),
            (r"\r", "\r", "r"),
            (r"\t", "\t", "t"),
            (r"\v", "\x0b", "v"),
            (r"\x41", "A", "x"),
            (r"\u00e9", "\u{e9}", "u"),
            (r"\U0001F600", "\u{1f600}", "U"),
        ] {
            assert_search(&format!("^[{escape}]$"), &[found], &[missed]);
        }
    }

    #[test]
    fn the_flags_without_an_equivalent_are_refused_in_every_group() {
        for (pattern, flag) in [
            (r"(?a)\w", 'a'),
            ("(?L)a", 'L'),
            ("(?u)a", 'u'),
            ("(?iu)a", 'u'),
            (r"(?a:\w)", 'a'),
            ("x(?-u:a)", 'u'),
        ] {
            assert_refused(
                pattern,
                &format!("the inline flag `{flag}` is not supported"),
            );
        }
    }

    #[test]
    fn global_flags_are_refused_after_the_start_or_when_they_remove_a_flag() {
        for (pattern, group) in [
            ("x(?m)y", "(?m)"),
            ("a|(?i)b", "(?i)"),
            ("((?i)a)", "(?i)"),
            ("(?-i)a", "(?-i)"),
            ("(?i-s)a", "(?i-s)"),
        ] {
            assert_refused(
                pattern,
                &format!(
                    "the global flags `{group}` must start the pattern and cannot remove a flag"
                ),
            );
        }
    }

    #[test]
    fn escapes_python_does_not_define_are_refused() {
        for (pattern, letter) in [
            (r"\h", 'h'),
            (r"[\h]", 'h'),
            (r"\G", 'G'),
            (r"\K", 'K'),
            (r"\k<a>", 'k'),
            (r"\p{L}", 'p'),
            (r"[\A]", 'A'),
            (r"[\B]", 'B'),
            (r"[\Z]", 'Z'),
            (r"[\z]", 'z'),
            (r"\x{41}", 'x'),
            (r"[\x4]", 'x'),
            (r"\u12", 'u'),
            (r"\U0041", 'U'),
        ] {
            assert_refused(pattern, &format!(r"bad escape `\{letter}`"));
        }
    }

    #[test]
    fn groups_python_does_not_define_are_refused() {
        for (pattern, group) in [
            ("(?U)a", "(?U"),
            ("(?<w>a)", "(?<"),
            ("(?|a)", "(?|"),
            ("(?)", "(?)"),
            ("(?", "(?"),
            ("(?P>w)", "(?P"),
            ("(?P<1>a)", "(?P<1"),
            ("(?P<n a)", "(?P<n"),
            ("(a)(?P=1)", "(?P=1"),
        ] {
            assert_refused(pattern, &format!("unknown group `{group}`"));
        }
    }

    #[test]
    fn what_the_engine_refuses_carries_its_cause() {
        for pattern in [
            "(",
            "a)",
            "[a",
            "[a--]",
            "a\\",
            r"\N{DASH}",
            r"[\N]",
            r"\1",
            r"(a)\2",
            "(?(a)b|c)",
            "(?(n)b)(?P<n>a)",
            "(?x:a#c\\\n)b",
        ] {
            let error = refusal(pattern);
            let LogPatternError::Refused { message } = &error else {
                panic!("{pattern:?}: {error:?}");
            };
            let engine = fancy_regex::Regex::new(&super::Translation::of(pattern).expect(pattern))
                .expect_err(pattern);
            assert_eq!(message, &engine.to_string(), "{pattern:?}");
            assert_eq!(
                error.to_string(),
                format!("the pattern does not compile: {message}")
            );
        }
    }

    #[test]
    fn escaped_angle_brackets_are_literals() {
        assert_search(r"\<a\>", &["<a>"], &["a"]);
        assert_search(r"^[\<\>]$", &["<", ">"], &["a"]);
    }

    #[test]
    fn a_search_abandoned_at_its_limit_finds_nothing() {
        assert_search(r"^(a+)+\1b", &["aab"], &[&"a".repeat(40)]);
    }
}

#[cfg(test)]
mod flow {
    use std::collections::BTreeMap;
    use std::ffi::OsStr;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use crate::process::Interrupts;
    use crate::programs::{Finished, RunPrograms};
    use crate::services::host::{HttpError, MemoryHost, ProviderHost};
    use crate::services::provider::ServiceProvider;
    use crate::services::tmux::Tmux;
    use crate::services::tmux::processes::ProcessError;

    const CONFIG: &str = "/ws/.winter/config/service-tmux/config.toml";
    const OWNED: &str = "winter-alpha\t/ws\talpha\n";

    #[derive(Debug, Clone)]
    struct Started {
        line: String,
        env: Vec<(String, String)>,
        remove: Vec<String>,
        stdin: Stdin,
        group: Group,
        deferring: bool,
        timeout: Option<Duration>,
        cwd: PathBuf,
    }

    /// A program port that records each call and answers the first scripted answer whose pattern the line holds.
    #[derive(Default)]
    struct Script {
        answers: Vec<(&'static str, Result<Finished, io::ErrorKind>)>,
        started: Mutex<Vec<Started>>,
        interrupt_on: Option<(&'static str, Arc<Interrupts>)>,
    }

    impl Script {
        fn answering(mut self, pattern: &'static str, finished: Finished) -> Self {
            self.answers.push((pattern, Ok(finished)));
            self
        }

        fn started(&self) -> Vec<Started> {
            self.started.lock().expect("started").clone()
        }

        fn lines(&self) -> Vec<String> {
            self.started().into_iter().map(|call| call.line).collect()
        }
    }

    impl RunPrograms for Script {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            let text = |word: &OsStr| word.to_string_lossy().into_owned();
            let line = call
                .args
                .iter()
                .map(|word| text(word))
                .collect::<Vec<_>>()
                .join(" ");
            self.started.lock().expect("started").push(Started {
                line: line.clone(),
                env: call
                    .env
                    .iter()
                    .map(|(key, value)| (text(key), text(value)))
                    .collect(),
                remove: call.remove.iter().map(|word| text(word)).collect(),
                stdin: call.stdin,
                group: call.group,
                deferring: call.interrupts.is_some(),
                timeout: call.timeout,
                cwd: call.cwd.to_owned(),
            });
            if let Some((pattern, interrupts)) = &self.interrupt_on
                && line.contains(pattern)
            {
                interrupts.note();
            }
            for (pattern, answer) in &self.answers {
                if line.contains(pattern) {
                    return answer.clone().map_err(io::Error::from);
                }
            }
            Ok(done(""))
        }
    }

    fn done(stdout: &str) -> Finished {
        ended(0, stdout, "")
    }

    fn ended(code: i32, stdout: &str, stderr: &str) -> Finished {
        Finished {
            exit: Exit::Code(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    /// A process-table double: a pid with no entry has no children and is gone.
    #[derive(Default)]
    struct Table {
        children: BTreeMap<u32, Result<Vec<u32>, ProcessError>>,
        elapsed: BTreeMap<u32, Result<Option<u64>, ProcessError>>,
    }

    impl ProcessTable for Table {
        fn children(&self, pid: u32) -> Result<Vec<u32>, ProcessError> {
            self.children.get(&pid).cloned().unwrap_or(Ok(Vec::new()))
        }

        fn elapsed(&self, pid: u32) -> Result<Option<u64>, ProcessError> {
            self.elapsed.get(&pid).cloned().unwrap_or(Ok(None))
        }
    }

    fn broken() -> ProcessError {
        ProcessError::Failed {
            program: "ps",
            exit: Exit::Code(2),
            stderr: "boom".to_owned(),
        }
    }

    fn service(name: &str, target: &str, extra: &str) -> String {
        format!(
            "[[service]]\nname = \"{name}\"\ntarget = \"{target}\"\nscope = \"project\"\n{extra}\n"
        )
    }

    /// One `status alpha` call over doubles, `api` at pane 0.0 whose shell is 101 with a child 201.
    struct Case {
        config: String,
        scope: &'static str,
        service: Option<&'static str>,
        vars: Vec<(&'static str, &'static str)>,
        launch: Vec<(String, String)>,
        host: MemoryHost,
        programs: Script,
        table: Table,
        interrupts: Arc<Interrupts>,
    }

    struct Observed {
        answer: Result<StatusDocument, ProviderFailure>,
        err: String,
    }

    impl Observed {
        fn doc(&self) -> &EnvStatus {
            &self.answer.as_ref().expect("a document").envs[0]
        }

        fn service(&self, name: &str) -> &ServiceStatus {
            self.doc()
                .services
                .iter()
                .find(|service| service.name == name)
                .expect("service")
        }

        fn failure(&self) -> &str {
            &self.answer.as_ref().expect_err("a failure").message
        }
    }

    impl Case {
        fn new(services: &str) -> Self {
            let host = MemoryHost::default();
            host.state
                .lock()
                .expect("state")
                .executable
                .insert("/usr/bin/tmux".into());
            host.create_dir_all(Path::new("/ws/alpha/.winter/logs"), 0o755)
                .expect("directory");
            let mut table = Table::default();
            table.children.insert(101, Ok(vec![201]));
            let programs = Script::default()
                .answering("list-sessions", done(OWNED))
                .answering("list-panes", done("0.0 101\n0.1 102\n"));
            Self {
                config: services.to_owned(),
                scope: "alpha",
                service: None,
                vars: Vec::new(),
                launch: Vec::new(),
                host,
                programs,
                table,
                interrupts: Arc::new(Interrupts::new()),
            }
        }

        fn sessions(mut self, rows: &'static str) -> Self {
            self.programs
                .answers
                .retain(|(pattern, _)| *pattern != "list-sessions");
            self.programs
                .answers
                .insert(0, ("list-sessions", Ok(done(rows))));
            self
        }

        fn answering(mut self, pattern: &'static str, finished: Finished) -> Self {
            self.programs.answers.insert(0, (pattern, Ok(finished)));
            self
        }

        fn launching(mut self, key: &str, value: &str) -> Self {
            self.launch.push((key.to_owned(), value.to_owned()));
            self
        }

        fn http(self, url: &str, answer: Result<u16, HttpError>) -> Self {
            self.host
                .state
                .lock()
                .expect("state")
                .http_results
                .insert(url.to_owned(), answer);
            self
        }

        fn run(&self) -> Observed {
            self.observe(|call, target, launch| observe(call, target, launch, &self.table))
        }

        fn observe(
            &self,
            act: impl FnOnce(
                &mut Invocation<'_, '_>,
                &Target,
                &LaunchEnvironment,
            ) -> Result<StatusDocument, ProviderFailure>,
        ) -> Observed {
            let files = MemoryFiles::default().with(CONFIG, self.config.as_bytes());
            let mut pairs = vec![("PATH".into(), "/usr/bin".into())];
            pairs.extend(
                self.vars
                    .iter()
                    .map(|(key, value)| ((*key).into(), (*value).into())),
            );
            let snapshot = ProcessEnv::from_vars(pairs);
            let mut err = Vec::new();
            let answer = {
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
                    host: &self.host,
                    programs: &self.programs,
                    interrupts: &self.interrupts,
                    diagnostics: &mut diagnostics,
                };
                let target = Target {
                    scope: self.scope.to_owned(),
                    service: self.service.map(str::to_owned),
                };
                let launch = LaunchEnvironment {
                    remove: Vec::new(),
                    env: self.launch.clone(),
                };
                act(&mut call, &target, &launch)
            };
            Observed {
                answer,
                err: String::from_utf8(err).expect("utf-8"),
            }
        }
    }

    fn api(extra: &str) -> Case {
        Case::new(&service("api", "0.0", &format!("cmd = \"run\"\n{extra}")))
    }

    #[test]
    fn an_owned_pane_with_a_child_runs_and_without_one_is_stopped() {
        let running = api("").run();
        assert_eq!(running.service("api").state, State::Running);
        assert_eq!(running.service("api").health, Health::Unknown);
        assert_eq!(
            running.service("api").handle.as_deref(),
            Some("winter-alpha:0.0")
        );
        assert_eq!(running.doc().session.as_deref(), Some("winter-alpha"));
        assert_eq!(running.err, "");

        let mut stopped = api("health = { type = \"cmd\", target = \"true\" }");
        stopped.table.children.clear();
        let stopped = stopped.run();
        assert_eq!(stopped.service("api").state, State::Stopped);
        assert_eq!(stopped.service("api").health, Health::Unhealthy);
        assert!(stopped.service("api").handle.is_some());
    }

    #[test]
    fn foreign_unmarked_and_absent_sessions_read_by_their_owner() {
        let foreign = api("").sessions("winter-alpha\t/other\talpha\n").run();
        assert_eq!(foreign.service("api").state, State::Stopped);
        assert_eq!(foreign.service("api").handle, None);
        assert!(foreign.err.contains("winter-alpha") && foreign.err.contains("/other"));

        let unmarked = api("health = { type = \"cmd\", target = \"true\" }")
            .sessions("winter-alpha\t\t\n")
            .run();
        assert_eq!(unmarked.service("api").state, State::Unknown);
        assert_eq!(unmarked.service("api").health, Health::Unknown);
        assert!(unmarked.err.contains("winter-alpha"));
        assert!(unmarked.err.contains("unproven"));

        let absent = api("").sessions("").run();
        assert_eq!(absent.service("api").state, State::Stopped);
        assert_eq!(absent.err, "");
    }

    #[test]
    fn a_missing_pane_is_stopped_with_one_warning_naming_it() {
        let text = [
            service("api", "0.0", "cmd = \"run\""),
            service("db", "0.5", "cmd = \"run\""),
        ]
        .concat();
        let seen = Case::new(&text).run();
        assert_eq!(seen.service("db").state, State::Stopped);
        assert_eq!(seen.service("db").handle, None);
        assert_eq!(seen.err.lines().count(), 1, "{}", seen.err);
        assert!(seen.err.contains("db@0.5"), "{}", seen.err);
        assert!(
            seen.err.contains("winter service down alpha"),
            "{}",
            seen.err
        );
        assert!(!seen.err.contains("api@"));
    }

    #[test]
    fn the_log_path_belongs_to_a_captured_service_whether_or_not_the_file_exists() {
        let text = [
            service("file", "0.0", "cmd = \"run\""),
            service("pane", "0.1", "cmd = \"run\"\nlog = \"pane\""),
            service("shell", "1.0", "cmd = \"\""),
        ]
        .concat();
        let seen = Case::new(&text).run();
        assert_eq!(
            seen.service("file").log_path.as_deref(),
            Some("/ws/alpha/.winter/logs/file.log")
        );
        assert_eq!(seen.service("pane").log_path, None);
        assert_eq!(seen.service("shell").log_path, None);
        assert_eq!(seen.service("file").since, None);
    }

    fn ported(extra: &str, scope: &'static str, launch: &[(&str, &str)]) -> Vec<u16> {
        let mut case = if scope == "workspace" {
            Case::new(
                "[[service]]\nname = \"api\"\ntarget = \"0.0\"\nscope = \"workspace\"\ncmd = \"run\"\n",
            )
        } else {
            Case::new(&service("api", "0.0", &format!("cmd = \"run\"\n{extra}")))
        };
        if scope == "workspace" {
            case.config.push_str(extra);
            case = case.sessions("winter-workspace\t/ws\tworkspace\n");
            case.scope = scope;
        }
        for (key, value) in launch {
            case = case.launching(key, value);
        }
        case.run().service("api").ports.clone()
    }

    #[test]
    fn ports_are_the_literal_or_the_base_plus_the_offset_within_range() {
        assert_eq!(ported("port = 8080", "alpha", &[]), [8080]);
        assert_eq!(ported("port = 70000", "alpha", &[]), Vec::<u16>::new());
        assert_eq!(ported("port = 0", "alpha", &[]), Vec::<u16>::new());
        let expression = "port = \"WINTER_PORT_BASE + 3\"";
        assert_eq!(
            ported(expression, "alpha", &[("WINTER_PORT_BASE", "5000")]),
            [5003]
        );
        assert_eq!(ported(expression, "alpha", &[]), Vec::<u16>::new());
        assert_eq!(
            ported(expression, "alpha", &[("WINTER_PORT_BASE", "50x0")]),
            Vec::<u16>::new()
        );
        assert_eq!(
            ported("", "alpha", &[("WINTER_PORT_BASE", "5000")]),
            Vec::<u16>::new()
        );
    }

    #[test]
    fn the_port_base_is_the_scopes_own_and_a_bad_one_is_null() {
        let seen = api("").launching("WINTER_PORT_BASE", "5000").run();
        assert_eq!(seen.doc().port_base, Some(5000));
        let seen = api("").launching("WINTER_PORT_BASE", "50x0").run();
        assert_eq!(seen.doc().port_base, None);
        assert_eq!(api("").run().doc().port_base, None);

        let workspace = |key: &str| {
            let mut case = Case::new(
                "[[service]]\nname = \"api\"\ntarget = \"0.0\"\nscope = \"workspace\"\ncmd = \"run\"\nport = \"WINTER_PORT_BASE + 1\"\n",
            )
            .sessions("winter-workspace\t/ws\tworkspace\n")
            .launching(key, "7000");
            case.scope = "workspace";
            case.run()
        };
        let own = workspace("WINTER_WORKSPACE_PORT_BASE");
        assert_eq!(own.doc().port_base, Some(7000));
        let other = workspace("WINTER_PORT_BASE");
        assert_eq!(other.doc().port_base, None);
    }

    fn url_case(target: &str, extra: &str) -> Case {
        api(&format!(
            "health = {{ type = \"url\", target = \"{target}\"{extra} }}"
        ))
    }

    #[test]
    fn a_url_probe_requests_the_resolved_url_for_five_seconds_and_a_2xx_is_healthy() {
        let case = url_case("http://localhost:${PORT}/health", "")
            .launching("PORT", "8081")
            .http("http://localhost:8081/health", Ok(200));
        let seen = case.run();
        assert_eq!(seen.service("api").health, Health::Healthy);
        let calls = case.host.state.lock().expect("state").http_calls.clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "http://localhost:8081/health");
        assert_eq!(calls[0].1, Duration::from_secs(5));
    }

    #[test]
    fn a_non_2xx_answer_and_an_error_are_unhealthy() {
        for answer in [Ok(302), Ok(500), Err(HttpError::Timeout)] {
            let case = url_case("http://h/", "").http("http://h/", answer);
            assert_eq!(case.run().service("api").health, Health::Unhealthy);
        }
        assert_eq!(
            url_case("http://h/", "").run().service("api").health,
            Health::Unhealthy
        );
    }

    #[test]
    fn a_missing_reference_is_unhealthy_with_no_request() {
        let case = url_case("http://h/${NOPE}", "").http("http://h/", Ok(200));
        assert_eq!(case.run().service("api").health, Health::Unhealthy);
        assert!(case.host.state.lock().expect("state").http_calls.is_empty());
    }

    #[test]
    fn the_declared_timeout_is_the_request_timeout_and_a_bad_one_asks_nothing() {
        let case = url_case("http://h/", ", timeout = 2").http("http://h/", Ok(200));
        assert_eq!(case.run().service("api").health, Health::Healthy);
        let calls = case.host.state.lock().expect("state").http_calls.clone();
        assert_eq!(calls[0].1, Duration::from_secs(2));

        let case = url_case("http://h/", ", timeout = 0").http("http://h/", Ok(200));
        assert_eq!(case.run().service("api").health, Health::Unhealthy);
        assert!(case.host.state.lock().expect("state").http_calls.is_empty());
    }

    fn proxied(vars: &[(&str, &str)]) -> Proxies {
        proxies(&ProcessEnv::from_vars(
            vars.iter()
                .map(|(key, value)| ((*key).into(), (*value).into())),
        ))
    }

    #[test]
    fn proxies_follow_getproxies_environment() {
        let both = proxied(&[
            ("HTTP_PROXY", "http://upper"),
            ("http_proxy", "http://lower"),
        ]);
        assert_eq!(
            both.by_scheme,
            [("http".to_owned(), "http://lower".to_owned())]
        );

        let cgi = proxied(&[("HTTP_PROXY", "http://upper"), ("REQUEST_METHOD", "GET")]);
        assert!(cgi.by_scheme.is_empty());

        let removed = proxied(&[("HTTP_PROXY", "http://upper"), ("http_proxy", "")]);
        assert!(removed.by_scheme.is_empty());

        let upper_only = proxied(&[("HTTPS_PROXY", "http://s"), ("NO_PROXY", "a.example")]);
        assert_eq!(
            upper_only.by_scheme,
            [("https".to_owned(), "http://s".to_owned())]
        );
        assert_eq!(upper_only.no_proxy.as_deref(), Some("a.example"));

        let lower = proxied(&[("NO_PROXY", "a.example"), ("no_proxy", "b.example")]);
        assert_eq!(lower.no_proxy.as_deref(), Some("b.example"));
        assert!(lower.by_scheme.is_empty());
    }

    #[test]
    fn the_request_carries_the_proxies_of_the_snapshot() {
        let mut case = url_case("http://h/", "").http("http://h/", Ok(200));
        case.vars = vec![("http_proxy", "http://p"), ("NO_PROXY", "x")];
        case.run();
        let calls = case.host.state.lock().expect("state").http_calls.clone();
        assert_eq!(
            calls[0].2,
            Proxies {
                by_scheme: vec![("http".to_owned(), "http://p".to_owned())],
                no_proxy: Some("x".to_owned()),
            }
        );
    }

    fn cmd_case(target: &str, extra: &str) -> Case {
        api(&format!(
            "health = {{ type = \"cmd\", target = \"{target}\"{extra} }}"
        ))
    }

    #[test]
    fn a_cmd_probe_is_healthy_on_exit_zero_and_unhealthy_otherwise() {
        let case = cmd_case("probe-ok", "");
        assert_eq!(case.run().service("api").health, Health::Healthy);
        let case = cmd_case("probe-no", "").answering("probe-no", ended(1, "", ""));
        assert_eq!(case.run().service("api").health, Health::Unhealthy);
        let mut case = cmd_case("probe-gone", "");
        case.programs
            .answers
            .insert(0, ("probe-gone", Err(io::ErrorKind::NotFound)));
        assert_eq!(case.run().service("api").health, Health::Unhealthy);
    }

    #[test]
    fn a_cmd_probe_runs_the_shell_shared_with_the_timeout_in_the_probe_environment() {
        let case = cmd_case("echo ${GREETING}", ", timeout = 0.1")
            .launching("GREETING", "hi")
            .launching("WINTER_ENV", "alpha");
        case.run();
        let call = case
            .programs
            .started()
            .into_iter()
            .find(|call| call.line.starts_with("/bin/sh -c"))
            .expect("the probe");
        assert_eq!(call.line, "/bin/sh -c echo hi");
        assert_eq!(call.group, Group::Shared);
        assert!(call.deferring);
        assert_eq!(call.stdin, Stdin::Inherit);
        assert_eq!(call.timeout, Some(Duration::from_millis(100)));
        assert_eq!(call.cwd, Path::new("/ws/alpha"));
        assert!(call.remove.contains(&"WINTER_ENV".to_owned()));
        assert!(call.env.contains(&("GREETING".to_owned(), "hi".to_owned())));
        assert!(
            call.env
                .contains(&("WINTER_ENV".to_owned(), "alpha".to_owned()))
        );
    }

    #[test]
    fn a_timed_out_cmd_probe_is_unhealthy() {
        let case = cmd_case("slow", ", timeout = 0.1").answering(
            "slow",
            Finished {
                exit: Exit::Signal(9),
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
        );
        assert_eq!(case.run().service("api").health, Health::Unhealthy);
    }

    fn log_case(pattern: &str, mode: &str) -> Case {
        api(&format!(
            "log = \"{mode}\"\nhealth = {{ type = \"log\", target = '{pattern}' }}"
        ))
    }

    #[test]
    fn a_pane_log_probe_searches_the_capture_and_a_failing_capture_fails_the_call() {
        let case = log_case("listening on \\d+", "pane")
            .answering("capture-pane", done("listening on 80\n"));
        assert_eq!(case.run().service("api").health, Health::Healthy);
        let case = log_case("nope", "pane").answering("capture-pane", done("listening\n"));
        assert_eq!(case.run().service("api").health, Health::Unhealthy);
        let case = log_case("x", "pane").answering("capture-pane", ended(1, "", "no pane"));
        let seen = case.run();
        assert!(seen.failure().contains("api"), "{}", seen.failure());
        assert!(seen.failure().contains("no pane"), "{}", seen.failure());
    }

    #[test]
    fn a_file_log_probe_reads_the_last_64k_and_an_absent_file_is_empty() {
        let path = Path::new("/ws/alpha/.winter/logs/api.log");
        let mut bytes = b"HEAD".to_vec();
        bytes.extend(vec![b'.'; 70_000]);
        bytes.extend(b"TAIL");

        let case = log_case("TAIL", "file");
        case.host.replace(path, &bytes).expect("file");
        assert_eq!(case.run().service("api").health, Health::Healthy);
        let case = log_case("HEAD", "file");
        case.host.replace(path, &bytes).expect("file");
        assert_eq!(case.run().service("api").health, Health::Unhealthy);

        let absent = log_case("\\A\\z", "file");
        assert_eq!(absent.run().service("api").health, Health::Healthy);
        let absent = log_case("x", "file");
        assert_eq!(absent.run().service("api").health, Health::Unhealthy);
    }

    #[test]
    fn a_log_pattern_the_translation_refuses_is_unhealthy() {
        let case = log_case("(?a)x", "pane").answering("capture-pane", done("x"));
        assert_eq!(case.run().service("api").health, Health::Unhealthy);
    }

    fn uptime_case(target: &str, table: impl FnOnce(&mut Table)) -> Observed {
        let mut case = api(&format!(
            "health = {{ type = \"uptime\", target = \"{target}\" }}"
        ));
        case.table.children.insert(101, Ok(vec![201, 202]));
        table(&mut case.table);
        case.run()
    }

    #[test]
    fn the_uptime_probe_takes_the_largest_elapsed_of_the_children() {
        let seen = uptime_case("30s", |table| {
            table.elapsed.insert(201, Ok(Some(10)));
            table.elapsed.insert(202, Ok(Some(40)));
        });
        assert_eq!(seen.service("api").health, Health::Healthy);
        let seen = uptime_case("30s", |table| {
            table.elapsed.insert(201, Ok(Some(10)));
            table.elapsed.insert(202, Ok(Some(20)));
        });
        assert_eq!(seen.service("api").health, Health::Unhealthy);
        let seen = uptime_case("30s", |_| {});
        assert_eq!(seen.service("api").health, Health::Unhealthy);
        let seen = uptime_case("30s", |table| {
            table.elapsed.insert(201, Err(broken()));
            table.elapsed.insert(202, Ok(Some(90)));
        });
        assert_eq!(seen.service("api").health, Health::Unhealthy);
        let seen = uptime_case("5w", |table| {
            table.elapsed.insert(201, Ok(Some(900_000_000)));
        });
        assert_eq!(seen.service("api").health, Health::Unhealthy);
    }

    #[test]
    fn an_unresolved_mapping_reference_fails_the_call_naming_service_and_key() {
        let case = api("env = { URL = \"${MISSING}/x\" }");
        let seen = case.run();
        let message = seen.failure();
        assert!(
            message.contains("'api'") && message.contains("env.URL"),
            "{message}"
        );
    }

    #[test]
    fn a_mapping_resolves_even_for_a_service_that_is_not_running() {
        let seen = api("env = { URL = \"${MISSING}/x\" }").sessions("").run();
        assert!(seen.failure().contains("env.URL"), "{}", seen.failure());
    }

    #[test]
    fn a_probe_sees_its_resolved_mapping() {
        let case = url_case("http://h/${PORT_ALIAS}", "").launching("PORT", "81");
        let mut case = case;
        case.config = service(
            "api",
            "0.0",
            "cmd = \"run\"\nenv = { PORT_ALIAS = \"${PORT}\" }\nhealth = { type = \"url\", target = \"http://h/${PORT_ALIAS}\" }",
        );
        let case = case.http("http://h/81", Ok(204));
        assert_eq!(case.run().service("api").health, Health::Healthy);
    }

    #[test]
    fn a_process_table_failure_fails_the_call_naming_the_service() {
        let mut case = api("");
        case.table.children.insert(101, Err(broken()));
        let seen = case.run();
        assert!(seen.failure().contains("'api'"), "{}", seen.failure());
    }

    #[test]
    fn an_env_file_source_that_fails_fails_the_call_and_no_scope_source_runs() {
        let mut case = api("env = { A = \"1\" }")
            .answering("winter-service-tmux-env", ended(3, "", "bad file"));
        case.config = format!("env_file = \".env\"\n{}", case.config);
        case.host
            .state
            .lock()
            .expect("state")
            .executable
            .insert("/bin/env".into());
        case.host
            .replace(Path::new("/ws/alpha/.env"), b"X=1\n")
            .expect("file");
        let seen = case.run();
        assert!(seen.failure().contains("bad file"), "{}", seen.failure());
        let started = case.programs.started();
        let source = started
            .iter()
            .find(|call| call.line.contains("winter-service-tmux-env"))
            .expect("the source");
        assert_eq!(source.group, Group::Shared);
        assert!(source.deferring);
        assert!(
            !case
                .programs
                .lines()
                .iter()
                .any(|line| line.contains("winter env"))
        );
    }

    #[test]
    fn status_starts_no_scope_source() {
        let case = api("env = { A = \"1\" }").launching("A", "0");
        let seen = case.run();
        assert!(seen.answer.is_ok());
        assert!(
            !case
                .programs
                .lines()
                .iter()
                .any(|line| line.contains("winter env"))
        );
    }

    #[test]
    fn an_interrupt_pending_during_a_probe_ends_the_call_before_the_next() {
        let text = [
            service(
                "api",
                "0.0",
                "cmd = \"run\"\nhealth = { type = \"cmd\", target = \"first\" }",
            ),
            service(
                "db",
                "0.1",
                "cmd = \"run\"\nhealth = { type = \"cmd\", target = \"second\" }",
            ),
        ]
        .concat();
        let mut case = Case::new(&text);
        case.table.children.insert(102, Ok(vec![202]));
        case.programs.interrupt_on = Some(("first", Arc::clone(&case.interrupts)));
        let seen = case.run();
        assert!(seen.failure().contains("interrupted"), "{}", seen.failure());
        assert!(
            !case
                .programs
                .lines()
                .iter()
                .any(|line| line.contains("second"))
        );
    }

    #[test]
    fn status_through_the_provider_reads_the_process_table_and_the_host() {
        let case = url_case("http://h/ok", "")
            .answering("pgrep -P 101", done("201\n"))
            .http("http://h/ok", Ok(200));
        let seen = case.observe(|call, target, launch| {
            let provider: &dyn ServiceProvider = &Tmux;
            provider.status(call, target, launch)
        });
        assert_eq!(seen.service("api").state, State::Running);
        assert_eq!(seen.service("api").health, Health::Healthy);

        let case = url_case("http://h/unset", "").answering("pgrep -P 101", done("201\n"));
        let seen = case.observe(|call, target, launch| {
            let provider: &dyn ServiceProvider = &Tmux;
            provider.status(call, target, launch)
        });
        assert_eq!(seen.service("api").health, Health::Unhealthy);
    }

    #[test]
    fn a_pgrep_failure_fails_status_naming_the_service() {
        let case = api("").answering("pgrep -P 101", ended(2, "", "bad option"));
        let seen = case.observe(|call, target, launch| {
            let provider: &dyn ServiceProvider = &Tmux;
            provider.status(call, target, launch)
        });
        assert!(seen.failure().contains("'api'"), "{}", seen.failure());
        assert!(seen.failure().contains("bad option"), "{}", seen.failure());
    }
}
