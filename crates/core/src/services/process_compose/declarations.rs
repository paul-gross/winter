//! The process-compose provider's service declarations: their types, their load from `config.toml`, and the
//! checks that run over what was loaded.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

use toml::{Table, Value};

use crate::config_model::{config_value, is_variable_name, value_type};
use crate::diagnostics::Diagnostics;
use crate::files::ReadFiles;
use crate::services::declarations::{
    DeclScope, Health, HealthKind, Port, Startup, command_alias, cwd_inside_scope, port_offset,
};
use crate::services::provider::{Backend, ProviderFailure};
use crate::termination::{ConfigValue, ValueType};
use crate::workspace_files::provider_configs;

/// What the provider's declaration file declares.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PcDeclarations {
    /// The services of a feature environment, in declaration order.
    pub services: Vec<PcService>,
    /// The services of the workspace, in declaration order.
    pub workspace_services: Vec<PcService>,
}

/// One `[[service]]`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PcService {
    pub name: String,
    /// The command line, as declared; never blank.
    pub cmd: String,
    /// With one leading `./` removed, and not otherwise normalized.
    pub cwd: Option<String>,
    /// `[service.env]`, in declaration order.
    pub env: Vec<(String, String)>,
    pub port: Option<Port>,
    /// Of kind url or cmd.
    pub health: Option<Health>,
    /// Bare names of services of the same scope.
    pub depends_on: Vec<String>,
    pub startup: Option<Startup>,
    pub restart: Option<Restart>,
}

/// `[service.restart]`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Restart {
    pub policy: RestartPolicy,
    pub backoff_seconds: Option<f64>,
    pub max_restarts: Option<i64>,
}

/// `restart.policy`: when the supervisor starts a process again after it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestartPolicy {
    No,
    OnFailure,
    Always,
}

impl RestartPolicy {
    /// The value as declared, which is also the supervisor's spelling.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::No => "no",
            Self::OnFailure => "on_failure",
            Self::Always => "always",
        }
    }
}

/// Why the declarations could not be loaded.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PcDeclarationError {
    #[error("{}: no such file", path.display())]
    Missing { path: PathBuf },
    #[error("{}: cannot be read: {cause}", path.display())]
    Read { path: PathBuf, cause: String },
    #[error("{}: is not UTF-8", path.display())]
    NotUtf8 { path: PathBuf },
    #[error("{}: invalid TOML: {cause}", path.display())]
    Toml { path: PathBuf, cause: String },
    /// The first fault in check order.
    #[error("{0}")]
    Fault(PcFault),
    /// Every violation, in check order.
    #[error("{}", listed(.0))]
    Invalid(Vec<PcViolation>),
}

impl PcDeclarationError {
    /// The failure every action of the provider answers for this error in the workspace at `root`.
    pub(crate) fn failure(&self, root: &Path) -> ProviderFailure {
        let file = match self {
            Self::Fault(_) | Self::Invalid(_) => format!("{}: ", config_path(root).display()),
            Self::Missing { .. } | Self::Read { .. } | Self::NotUtf8 { .. } | Self::Toml { .. } => {
                String::new()
            }
        };
        ProviderFailure {
            kind: crate::services::provider::ProviderFailureKind::Other,
            exit: 1,
            message: format!("{file}{self}"),
        }
    }
}

/// The violations, one to a line.
fn listed(violations: &[PcViolation]) -> String {
    let lines: Vec<String> = violations.iter().map(ToString::to_string).collect();
    format!("invalid declarations:\n  {}", lines.join("\n  "))
}

/// What the type of a value that may be absent reads as in a message.
fn found_text(found: &Option<ValueType>) -> String {
    match found {
        Some(found) => format!("not {found}"),
        None => "absent".to_owned(),
    }
}

/// The first fault of the file. An entry's `index` counts `[[service]]` from 0.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PcFault {
    #[error("`service` must be an array of tables, not {found}")]
    ServiceNotArray { found: ValueType },
    #[error("`[[service]]` entry {index} must be a table, not {found}")]
    EntryNotTable { index: usize, found: ValueType },
    #[error("`[[service]]` entry {index} has no `name`")]
    NameMissing { index: usize },
    #[error("`[[service]]` entry {index}: `name` must be a string, not {found}")]
    NameType { index: usize, found: ValueType },
    #[error("service '{name}': `scope` must be \"project\" or \"workspace\", not {value}")]
    ScopeValue { name: String, value: ConfigValue },
    /// `found` is `None` where a required key is absent.
    #[error(
        "service '{name}': `{field}` must be of the right type, {}",
        found_text(found)
    )]
    FieldType {
        name: String,
        field: PcField,
        found: Option<ValueType>,
    },
    #[error(
        "service '{name}': the process-compose provider runs a command; give the service a `cmd`, or leave it to the tmux provider"
    )]
    InteractiveRefused { name: String },
    #[error(
        "service '{name}': a `{kind}` health probe is not supported by the process-compose provider; use `url` or `cmd`"
    )]
    HealthUnsupported { name: String, kind: &'static str },
    #[error("service '{name}': `health.type` must be \"url\" or \"cmd\", not '{value}'")]
    HealthTypeValue { name: String, value: String },
    #[error("service '{name}': `env.{key}` must be a string, not {found}")]
    EnvValue {
        name: String,
        key: String,
        found: ValueType,
    },
    #[error("service '{name}': item {item} of `depends_on` must be a string, not {found}")]
    DependsOnItem {
        name: String,
        item: usize,
        found: ValueType,
    },
    #[error(
        "service '{name}': `depends_on` item '{item}' names another scope; reference a service of the same scope by its bare name"
    )]
    CrossScopeDependsOn { name: String, item: String },
    #[error(
        "service '{name}': `restart.policy` must be \"no\", \"on_failure\", or \"always\", not '{value}'"
    )]
    RestartPolicyValue { name: String, value: String },
}

/// A key of a `[[service]]` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcField {
    Cmd,
    Cwd,
    Env,
    Port,
    Health,
    HealthType,
    HealthTarget,
    HealthTimeout,
    DependsOn,
    Startup,
    StartupRetries,
    StartupRetryDelay,
    Restart,
    RestartPolicy,
    RestartBackoff,
    RestartMax,
}

impl fmt::Display for PcField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Cmd => "cmd",
            Self::Cwd => "cwd",
            Self::Env => "env",
            Self::Port => "port",
            Self::Health => "health",
            Self::HealthType => "health.type",
            Self::HealthTarget => "health.target",
            Self::HealthTimeout => "health.timeout",
            Self::DependsOn => "depends_on",
            Self::Startup => "startup",
            Self::StartupRetries => "startup.retries",
            Self::StartupRetryDelay => "startup.retry_delay",
            Self::Restart => "restart",
            Self::RestartPolicy => "restart.policy",
            Self::RestartBackoff => "restart.backoff_seconds",
            Self::RestartMax => "restart.max_restarts",
        })
    }
}

/// What is wrong with declarations that loaded.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PcViolation {
    #[error("service name '{name}' is declared more than once")]
    DuplicateName { name: String },
    #[error("{} service '{name}': `cwd` '{value}' is outside the scope root", scope_label(*scope))]
    CwdOutside {
        scope: DeclScope,
        name: String,
        value: String,
    },
    #[error(
        "{} service '{name}': `port` '{value}' is not an integer or `WINTER_PORT_BASE + <offset>`",
        scope_label(*scope)
    )]
    PortExpression {
        scope: DeclScope,
        name: String,
        value: String,
    },
    #[error("{} service '{name}': `port` {value} is not in 1..=65535", scope_label(*scope))]
    PortRange {
        scope: DeclScope,
        name: String,
        value: i64,
    },
    #[error("{} service '{name}': `health.timeout` {value} must be positive", scope_label(*scope))]
    HealthTimeout {
        scope: DeclScope,
        name: String,
        value: f64,
    },
    #[error(
        "{} service '{name}': `startup.retries` and `startup.retry_delay` must not be negative",
        scope_label(*scope)
    )]
    StartupNegative { scope: DeclScope, name: String },
    #[error(
        "{} service '{name}': `restart.max_restarts` {value} must not be negative",
        scope_label(*scope)
    )]
    RestartMaxNegative {
        scope: DeclScope,
        name: String,
        value: i64,
    },
    #[error(
        "{} service '{name}': `restart.backoff_seconds` {value} must not be negative",
        scope_label(*scope)
    )]
    RestartBackoffNegative {
        scope: DeclScope,
        name: String,
        value: f64,
    },
    #[error("{} service '{name}': `env` key '{key}' is not a shell variable name", scope_label(*scope))]
    EnvKey {
        scope: DeclScope,
        name: String,
        key: String,
    },
    #[error("{} service '{name}' depends on itself", scope_label(*scope))]
    DependsOnSelf { scope: DeclScope, name: String },
    #[error(
        "{} service '{name}': `depends_on` '{dep}' is not a service of the same scope",
        scope_label(*scope)
    )]
    DependsOnUnknown {
        scope: DeclScope,
        name: String,
        dep: String,
    },
    /// `path` repeats its first node at the end.
    #[error("{} services depend on each other in a cycle: {}", scope_label(*scope), path.join(" -> "))]
    DependsOnCycle { scope: DeclScope, path: Vec<String> },
}

fn scope_label(scope: DeclScope) -> &'static str {
    match scope {
        DeclScope::Project => "project",
        DeclScope::Workspace => "workspace",
    }
}

/// The declaration file of the workspace at `root`.
fn config_path(root: &Path) -> PathBuf {
    let [current, _] = provider_configs(root, Backend::ProcessCompose.name());
    current
}

/// Reads the declaration file of the workspace at `root`, which is required, builds the declarations, and checks
/// them. It reads nothing else, and starts no process.
pub(crate) fn load(
    files: &dyn ReadFiles,
    root: &Path,
    diagnostics: &mut Diagnostics<'_>,
) -> Result<PcDeclarations, PcDeclarationError> {
    let document = read(files, &config_path(root))?;
    let declarations = build(&document, diagnostics).map_err(PcDeclarationError::Fault)?;
    let violations = violations(&declarations);
    if violations.is_empty() {
        Ok(declarations)
    } else {
        Err(PcDeclarationError::Invalid(violations))
    }
}

/// The document of the file at `path`, which must be there.
fn read(files: &dyn ReadFiles, path: &Path) -> Result<Table, PcDeclarationError> {
    let path_of = || path.to_path_buf();
    let bytes = files.read(path).map_err(|error| PcDeclarationError::Read {
        path: path_of(),
        cause: error.to_string(),
    })?;
    let Some(bytes) = bytes else {
        return Err(PcDeclarationError::Missing { path: path_of() });
    };
    let text =
        String::from_utf8(bytes).map_err(|_| PcDeclarationError::NotUtf8 { path: path_of() })?;
    toml::from_str(&text).map_err(|error| PcDeclarationError::Toml {
        path: path_of(),
        cause: error.to_string(),
    })
}

/// The declarations of `document`, or the first fault in check order.
fn build(document: &Table, diagnostics: &mut Diagnostics<'_>) -> Result<PcDeclarations, PcFault> {
    let entries = match document.get("service") {
        None => &[][..],
        Some(Value::Array(entries)) => entries,
        Some(value) => {
            return Err(PcFault::ServiceNotArray {
                found: value_type(value),
            });
        }
    };
    let mut services = Vec::new();
    let mut workspace_services = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let Value::Table(table) = entry else {
            return Err(PcFault::EntryNotTable {
                index,
                found: value_type(entry),
            });
        };
        let mut table = table.clone();
        command_alias(&mut table, diagnostics);
        let (service, scope) = service(index, &table)?;
        match scope {
            DeclScope::Project => services.push(service),
            DeclScope::Workspace => workspace_services.push(service),
        }
    }
    Ok(PcDeclarations {
        services,
        workspace_services,
    })
}

/// The service of the entry at `index`, and its scope.
fn service(index: usize, table: &Table) -> Result<(PcService, DeclScope), PcFault> {
    let name = match table.get("name") {
        None => return Err(PcFault::NameMissing { index }),
        Some(Value::String(name)) if !name.is_empty() => name.as_str(),
        Some(value) if value.as_str().is_some() || crate::config_model::is_empty_form(value) => {
            return Err(PcFault::NameMissing { index });
        }
        Some(value) => {
            return Err(PcFault::NameType {
                index,
                found: value_type(value),
            });
        }
    };
    let entry = Entry { name, table };

    let scope = entry.scope()?;
    let cmd = entry.cmd()?;
    let cwd = entry
        .string("cwd", PcField::Cwd)?
        .map(|cwd| match cwd.strip_prefix("./") {
            Some(rest) => rest.to_owned(),
            None => cwd,
        });
    let env = entry.env()?;
    let port = entry.port()?;
    let health = entry.health()?;
    let depends_on = entry.depends_on(scope)?;
    let startup = entry.startup()?;
    let restart = entry.restart()?;

    let service = PcService {
        name: name.to_owned(),
        cmd,
        cwd,
        env,
        port,
        health,
        depends_on,
        startup,
        restart,
    };
    Ok((service, scope))
}

/// An entry whose name has been read, which its faults carry.
struct Entry<'t> {
    name: &'t str,
    table: &'t Table,
}

impl Entry<'_> {
    fn field_type(&self, field: PcField, found: Option<&Value>) -> PcFault {
        PcFault::FieldType {
            name: self.name.to_owned(),
            field,
            found: found.map(value_type),
        }
    }

    fn string(&self, key: &str, field: PcField) -> Result<Option<String>, PcFault> {
        match self.table.get(key) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(value) => Err(self.field_type(field, Some(value))),
        }
    }

    fn table_of(&self, key: &str, field: PcField) -> Result<Option<&Table>, PcFault> {
        match self.table.get(key) {
            None => Ok(None),
            Some(Value::Table(table)) => Ok(Some(table)),
            Some(value) => Err(self.field_type(field, Some(value))),
        }
    }

    /// The string `key` of `table`, which must be there.
    fn required(&self, table: &Table, key: &str, field: PcField) -> Result<String, PcFault> {
        match table.get(key) {
            Some(Value::String(text)) => Ok(text.clone()),
            other => Err(self.field_type(field, other)),
        }
    }

    /// The number of seconds `key` of `table` gives, an integer or a float.
    fn seconds(&self, table: &Table, key: &str, field: PcField) -> Result<Option<f64>, PcFault> {
        match table.get(key) {
            None => Ok(None),
            Some(Value::Integer(number)) => Ok(Some(*number as f64)),
            Some(Value::Float(number)) => Ok(Some(*number)),
            Some(value) => Err(self.field_type(field, Some(value))),
        }
    }

    /// The integer `key` of `table`.
    fn integer(&self, table: &Table, key: &str, field: PcField) -> Result<Option<i64>, PcFault> {
        match table.get(key) {
            None => Ok(None),
            Some(Value::Integer(number)) => Ok(Some(*number)),
            Some(value) => Err(self.field_type(field, Some(value))),
        }
    }

    fn scope(&self) -> Result<DeclScope, PcFault> {
        match self.table.get("scope") {
            None => Ok(DeclScope::Project),
            Some(Value::String(scope)) if scope == "project" => Ok(DeclScope::Project),
            Some(Value::String(scope)) if scope == "workspace" => Ok(DeclScope::Workspace),
            Some(value) => Err(PcFault::ScopeValue {
                name: self.name.to_owned(),
                value: config_value(value),
            }),
        }
    }

    /// The `cmd`, which is required and holds more than white space.
    fn cmd(&self) -> Result<String, PcFault> {
        match self.string("cmd", PcField::Cmd)? {
            Some(cmd) if !cmd.trim().is_empty() => Ok(cmd),
            _ => Err(PcFault::InteractiveRefused {
                name: self.name.to_owned(),
            }),
        }
    }

    fn env(&self) -> Result<Vec<(String, String)>, PcFault> {
        let Some(table) = self.table_of("env", PcField::Env)? else {
            return Ok(Vec::new());
        };
        let variable = |(key, value): (&String, &Value)| match value {
            Value::String(text) => Ok((key.clone(), text.clone())),
            _ => Err(PcFault::EnvValue {
                name: self.name.to_owned(),
                key: key.clone(),
                found: value_type(value),
            }),
        };
        table.iter().map(variable).collect()
    }

    fn port(&self) -> Result<Option<Port>, PcFault> {
        match self.table.get("port") {
            None => Ok(None),
            Some(Value::Integer(number)) => Ok(Some(Port::Literal(*number))),
            Some(Value::String(expression)) => Ok(Some(Port::Expression(expression.clone()))),
            Some(value) => Err(self.field_type(PcField::Port, Some(value))),
        }
    }

    fn health(&self) -> Result<Option<Health>, PcFault> {
        let Some(table) = self.table_of("health", PcField::Health)? else {
            return Ok(None);
        };
        let kind = self.required(table, "type", PcField::HealthType)?;
        let target = self.required(table, "target", PcField::HealthTarget)?;
        let name = || self.name.to_owned();
        let kind = match kind.as_str() {
            "url" => HealthKind::Url,
            "cmd" => HealthKind::Cmd,
            "log" | "uptime" => {
                return Err(PcFault::HealthUnsupported {
                    name: name(),
                    kind: if kind == "log" { "log" } else { "uptime" },
                });
            }
            _ => {
                return Err(PcFault::HealthTypeValue {
                    name: name(),
                    value: kind,
                });
            }
        };
        let timeout = self.seconds(table, "timeout", PcField::HealthTimeout)?;
        Ok(Some(Health {
            kind,
            target,
            timeout,
        }))
    }

    /// The names of the same scope; `workspace/<name>` is reduced to `<name>` on a workspace service.
    fn depends_on(&self, scope: DeclScope) -> Result<Vec<String>, PcFault> {
        let items = match self.table.get("depends_on") {
            None => return Ok(Vec::new()),
            Some(Value::Array(items)) => items,
            Some(value) => return Err(self.field_type(PcField::DependsOn, Some(value))),
        };
        let mut names = Vec::new();
        for (item, value) in items.iter().enumerate() {
            let Value::String(text) = value else {
                return Err(PcFault::DependsOnItem {
                    name: self.name.to_owned(),
                    item,
                    found: value_type(value),
                });
            };
            if !text.contains('/') {
                names.push(text.clone());
                continue;
            }
            let own_scope = text
                .strip_prefix("workspace/")
                .filter(|rest| !rest.is_empty());
            match own_scope {
                Some(rest) if scope == DeclScope::Workspace => names.push(rest.to_owned()),
                _ => {
                    return Err(PcFault::CrossScopeDependsOn {
                        name: self.name.to_owned(),
                        item: text.clone(),
                    });
                }
            }
        }
        Ok(names)
    }

    fn startup(&self) -> Result<Option<Startup>, PcFault> {
        let Some(table) = self.table_of("startup", PcField::Startup)? else {
            return Ok(None);
        };
        let retries = self
            .integer(table, "retries", PcField::StartupRetries)?
            .unwrap_or(0);
        let retry_delay = self
            .seconds(table, "retry_delay", PcField::StartupRetryDelay)?
            .unwrap_or(2.0);
        Ok(Some(Startup {
            retries,
            retry_delay,
        }))
    }

    fn restart(&self) -> Result<Option<Restart>, PcFault> {
        let Some(table) = self.table_of("restart", PcField::Restart)? else {
            return Ok(None);
        };
        let policy = match self
            .required(table, "policy", PcField::RestartPolicy)?
            .as_str()
        {
            "no" => RestartPolicy::No,
            "on_failure" => RestartPolicy::OnFailure,
            "always" => RestartPolicy::Always,
            value => {
                return Err(PcFault::RestartPolicyValue {
                    name: self.name.to_owned(),
                    value: value.to_owned(),
                });
            }
        };
        let backoff_seconds = self.seconds(table, "backoff_seconds", PcField::RestartBackoff)?;
        let max_restarts = self.integer(table, "max_restarts", PcField::RestartMax)?;
        Ok(Some(Restart {
            policy,
            backoff_seconds,
            max_restarts,
        }))
    }
}

/// Every violation of `declarations`, in check order: the names of both lists, then for each list, project
/// first, the values of each service and then the `depends_on` checks.
fn violations(declarations: &PcDeclarations) -> Vec<PcViolation> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let all = declarations
        .services
        .iter()
        .chain(&declarations.workspace_services);
    for service in all {
        if !seen.insert(service.name.as_str()) {
            found.push(PcViolation::DuplicateName {
                name: service.name.clone(),
            });
        }
    }
    for (scope, list) in [
        (DeclScope::Project, &declarations.services),
        (DeclScope::Workspace, &declarations.workspace_services),
    ] {
        for service in list {
            value_violations(scope, service, &mut found);
        }
        dependency_violations(scope, list, &mut found);
    }
    found
}

fn value_violations(scope: DeclScope, service: &PcService, found: &mut Vec<PcViolation>) {
    let name = || service.name.clone();
    if let Some(cwd) = &service.cwd
        && !cwd_inside_scope(cwd)
    {
        found.push(PcViolation::CwdOutside {
            scope,
            name: name(),
            value: cwd.clone(),
        });
    }
    match &service.port {
        Some(Port::Expression(expression)) if port_offset(expression).is_none() => {
            found.push(PcViolation::PortExpression {
                scope,
                name: name(),
                value: expression.clone(),
            });
        }
        Some(Port::Literal(number)) if !(1..=65535).contains(number) => {
            found.push(PcViolation::PortRange {
                scope,
                name: name(),
                value: *number,
            });
        }
        _ => {}
    }
    if let Some(timeout) = service.health.as_ref().and_then(|health| health.timeout)
        && timeout <= 0.0
    {
        found.push(PcViolation::HealthTimeout {
            scope,
            name: name(),
            value: timeout,
        });
    }
    if let Some(startup) = &service.startup
        && (startup.retries < 0 || startup.retry_delay < 0.0)
    {
        found.push(PcViolation::StartupNegative {
            scope,
            name: name(),
        });
    }
    if let Some(restart) = &service.restart {
        if let Some(value) = restart.max_restarts.filter(|value| *value < 0) {
            found.push(PcViolation::RestartMaxNegative {
                scope,
                name: name(),
                value,
            });
        }
        if let Some(value) = restart.backoff_seconds.filter(|value| *value < 0.0) {
            found.push(PcViolation::RestartBackoffNegative {
                scope,
                name: name(),
                value,
            });
        }
    }
    for (key, _) in &service.env {
        if !is_variable_name(key) {
            found.push(PcViolation::EnvKey {
                scope,
                name: name(),
                key: key.clone(),
            });
        }
    }
}

/// The self and unknown references of `list`, then its first dependency cycle.
fn dependency_violations(scope: DeclScope, list: &[PcService], found: &mut Vec<PcViolation>) {
    let known: HashSet<&str> = list.iter().map(|service| service.name.as_str()).collect();
    let mut nodes: Vec<(&str, Vec<&str>)> = Vec::new();
    for service in list {
        let mut edges = Vec::new();
        for dep in &service.depends_on {
            if *dep == service.name {
                found.push(PcViolation::DependsOnSelf {
                    scope,
                    name: service.name.clone(),
                });
            } else if !known.contains(dep.as_str()) {
                found.push(PcViolation::DependsOnUnknown {
                    scope,
                    name: service.name.clone(),
                    dep: dep.clone(),
                });
            } else {
                edges.push(dep.as_str());
            }
        }
        // The graph is keyed by name: a repeated name keeps its first place and its last edges.
        match nodes.iter_mut().find(|(name, _)| *name == service.name) {
            Some(node) => node.1 = edges,
            None => nodes.push((service.name.as_str(), edges)),
        }
    }
    if let Some(path) = first_cycle(&nodes) {
        found.push(PcViolation::DependsOnCycle { scope, path });
    }
}

/// The first cycle of a depth-first walk of `nodes` in order, its first node repeated at the end.
fn first_cycle(nodes: &[(&str, Vec<&str>)]) -> Option<Vec<String>> {
    fn visit<'n>(
        node: &'n str,
        nodes: &[(&'n str, Vec<&'n str>)],
        path: &mut Vec<&'n str>,
        done: &mut HashSet<&'n str>,
    ) -> Option<Vec<String>> {
        path.push(node);
        let edges = nodes
            .iter()
            .find(|(name, _)| *name == node)
            .map_or(&[][..], |(_, edges)| edges.as_slice());
        for &next in edges {
            if let Some(at) = path.iter().position(|held| *held == next) {
                let mut cycle: Vec<String> =
                    path[at..].iter().map(|held| (*held).to_owned()).collect();
                cycle.push(next.to_owned());
                return Some(cycle);
            }
            if !done.contains(next)
                && let Some(cycle) = visit(next, nodes, path, done)
            {
                return Some(cycle);
            }
        }
        path.pop();
        done.insert(node);
        None
    }

    let mut done = HashSet::new();
    nodes
        .iter()
        .filter_map(|(name, _)| {
            if done.contains(name) {
                None
            } else {
                visit(name, nodes, &mut Vec::new(), &mut done)
            }
        })
        .next()
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;

    use super::*;
    use crate::files::MemoryFiles;
    use crate::logging::Log;

    const CONFIG: &str = "/ws/.winter/config/service-process-compose/config.toml";
    const LOCAL: &str = "/ws/.winter/config/service-process-compose/config.local.toml";

    /// The load of the workspace `/ws` over `files`, and what it wrote.
    fn loaded(files: &MemoryFiles) -> (Result<PcDeclarations, PcDeclarationError>, String) {
        let mut err = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        };
        let answer = load(files, Path::new("/ws"), &mut diagnostics);
        (answer, String::from_utf8(err).expect("UTF-8"))
    }

    fn committed(text: &str) -> MemoryFiles {
        MemoryFiles::default().with(CONFIG, text.as_bytes())
    }

    fn declarations(text: &str) -> PcDeclarations {
        loaded(&committed(text)).0.expect("loads")
    }

    fn fault(text: &str) -> PcFault {
        match loaded(&committed(text)).0 {
            Err(PcDeclarationError::Fault(fault)) => fault,
            other => panic!("{text}: {other:?}"),
        }
    }

    fn violations(text: &str) -> Vec<PcViolation> {
        match loaded(&committed(text)).0 {
            Err(PcDeclarationError::Invalid(found)) => found,
            other => panic!("{text}: {other:?}"),
        }
    }

    /// One service `api` with `keys` beside its name and a command.
    fn api(keys: &str) -> String {
        format!("[[service]]\nname = \"api\"\ncmd = \"run\"\n{keys}\n")
    }

    fn field_type(keys: &str, field: PcField, found: Option<ValueType>) {
        let expected = PcFault::FieldType {
            name: "api".to_owned(),
            field,
            found,
        };
        assert_eq!(fault(&api(keys)), expected, "{keys}");
    }

    fn names(services: &[PcService]) -> Vec<&str> {
        services.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn every_key_is_read() {
        let loaded = declarations(
            r#"
            session_prefix = 5
            [logs]
            x = 1
            [[service]]
            name = "api"
            cmd = "run"
            target = 5
            log = "memory"
            cwd = "./api"
            port = "WINTER_PORT_BASE + 1"
            depends_on = ["cache"]
            env = { B = "2", A = "1" }
            health = { type = "url", target = "http://x", timeout = 3 }
            startup = { retries = 4 }
            restart = { policy = "always", backoff_seconds = 1.5, max_restarts = 3 }
            [[service]]
            name = "cache"
            cmd = "cache"
            [[service]]
            name = "db"
            cmd = "db"
            scope = "workspace"
            port = 5432
            "#,
        );
        let expected = PcService {
            name: "api".to_owned(),
            cmd: "run".to_owned(),
            cwd: Some("api".to_owned()),
            env: vec![
                ("A".to_owned(), "1".to_owned()),
                ("B".to_owned(), "2".to_owned()),
            ],
            port: Some(Port::Expression("WINTER_PORT_BASE + 1".to_owned())),
            health: Some(Health {
                kind: HealthKind::Url,
                target: "http://x".to_owned(),
                timeout: Some(3.0),
            }),
            depends_on: vec!["cache".to_owned()],
            startup: Some(Startup {
                retries: 4,
                retry_delay: 2.0,
            }),
            restart: Some(Restart {
                policy: RestartPolicy::Always,
                backoff_seconds: Some(1.5),
                max_restarts: Some(3),
            }),
        };
        assert_eq!(names(&loaded.services), ["api", "cache"]);
        assert_eq!(loaded.services[0].name, expected.name);
        assert_eq!(loaded.services[0].cmd, expected.cmd);
        assert_eq!(loaded.services[0].cwd, expected.cwd);
        assert_eq!(loaded.services[0].port, expected.port);
        assert_eq!(loaded.services[0].health, expected.health);
        assert_eq!(loaded.services[0].startup, expected.startup);
        assert_eq!(loaded.services[0].restart, expected.restart);
        assert_eq!(loaded.services[0].depends_on, expected.depends_on);
        assert_eq!(names(&loaded.workspace_services), ["db"]);
    }

    #[test]
    fn each_restart_policy_is_stored_as_declared() {
        for (value, policy) in [
            ("no", RestartPolicy::No),
            ("on_failure", RestartPolicy::OnFailure),
            ("always", RestartPolicy::Always),
        ] {
            let loaded = declarations(&api(&format!("restart = {{ policy = \"{value}\" }}")));
            let restart = loaded.services[0].restart.as_ref().expect("restart");
            assert_eq!(restart.policy, policy);
            assert_eq!(policy.as_str(), value);
        }
    }

    #[test]
    fn the_cmd_of_a_command_alias_is_stored() {
        let loaded = declarations("[[service]]\nname = \"api\"\ncommand = \"serve --port 1\"\n");
        assert_eq!(loaded.services[0].cmd, "serve --port 1");
    }

    #[test]
    fn a_missing_unreadable_non_utf8_or_invalid_file_is_its_error() {
        let missing = loaded(&MemoryFiles::default()).0;
        assert!(matches!(missing, Err(PcDeclarationError::Missing { .. })));
        let failing = MemoryFiles::default().failing(CONFIG, io::ErrorKind::PermissionDenied);
        assert!(matches!(
            loaded(&failing).0,
            Err(PcDeclarationError::Read { .. })
        ));
        let bytes = MemoryFiles::default().with(CONFIG, &[0xff, 0xfe]);
        assert!(matches!(
            loaded(&bytes).0,
            Err(PcDeclarationError::NotUtf8 { .. })
        ));
        assert!(matches!(
            loaded(&committed("= nope")).0,
            Err(PcDeclarationError::Toml { .. })
        ));
    }

    #[test]
    fn a_local_file_beside_it_changes_nothing() {
        let files =
            committed(&api("")).with(LOCAL, b"[[service]]\nname = \"extra\"\ncmd = \"x\"\n");
        let loaded = loaded(&files).0.expect("loads");
        assert_eq!(names(&loaded.services), ["api"]);
    }

    #[test]
    fn a_service_that_is_not_an_array_is_a_fault() {
        assert_eq!(
            fault("service = 3"),
            PcFault::ServiceNotArray {
                found: ValueType::Integer
            }
        );
    }

    #[test]
    fn an_entry_that_is_not_a_table_is_a_fault() {
        assert_eq!(
            fault("service = [3]"),
            PcFault::EntryNotTable {
                index: 0,
                found: ValueType::Integer
            }
        );
    }

    #[test]
    fn falsy_names_are_missing_and_other_non_strings_are_a_type_fault() {
        for name in ["\"\"", "0", "0.0", "false", "[]", "{}"] {
            let text = format!("[[service]]\nname = {name}\ncmd = \"x\"");
            assert_eq!(fault(&text), PcFault::NameMissing { index: 0 }, "{name}");
        }
        assert_eq!(
            fault("[[service]]\ncmd = \"x\""),
            PcFault::NameMissing { index: 0 }
        );
        assert_eq!(
            fault("[[service]]\nname = 1\ncmd = \"x\""),
            PcFault::NameType {
                index: 0,
                found: ValueType::Integer
            }
        );
    }

    #[test]
    fn a_scope_that_is_neither_project_nor_workspace_is_a_fault() {
        assert!(matches!(
            fault(&api("scope = \"other\"")),
            PcFault::ScopeValue { .. }
        ));
    }

    #[test]
    fn an_absent_or_blank_cmd_is_refused_naming_the_provider_and_tmux() {
        for text in [
            "[[service]]\nname = \"api\"",
            "[[service]]\nname = \"api\"\ncmd = \"  \"",
            "[[service]]\nname = \"api\"\ncommand = \"\"",
        ] {
            let found = fault(text);
            assert_eq!(
                found,
                PcFault::InteractiveRefused {
                    name: "api".to_owned()
                },
                "{text}"
            );
            let message = found.to_string();
            assert!(message.contains("process-compose") && message.contains("tmux"));
        }
        field_type_cmd();
    }

    fn field_type_cmd() {
        let found = fault("[[service]]\nname = \"api\"\ncmd = 3");
        assert_eq!(
            found,
            PcFault::FieldType {
                name: "api".to_owned(),
                field: PcField::Cmd,
                found: Some(ValueType::Integer)
            }
        );
    }

    #[test]
    fn the_command_alias_warns_once_when_alone_and_not_when_beside_cmd() {
        let (answer, written) = loaded(&committed("[[service]]\nname = \"api\"\ncommand = \"x\""));
        assert!(answer.is_ok());
        assert_eq!(written.lines().count(), 1, "{written}");
        assert!(written.contains("'api'"));
        let (answer, written) = loaded(&committed(
            "[[service]]\nname = \"api\"\ncmd = \"x\"\ncommand = \"y\"",
        ));
        assert!(answer.is_ok());
        assert_eq!(written, "");
    }

    #[test]
    fn an_earlier_alias_warning_is_written_even_when_a_later_entry_faults() {
        let (answer, written) = loaded(&committed(
            "[[service]]\nname = \"a\"\ncommand = \"x\"\n[[service]]\nname = \"b\"",
        ));
        assert!(answer.is_err());
        assert!(written.contains("'a'"), "{written}");
    }

    #[test]
    fn field_types_are_checked() {
        field_type("cwd = 1", PcField::Cwd, Some(ValueType::Integer));
        field_type("env = 1", PcField::Env, Some(ValueType::Integer));
        field_type("port = true", PcField::Port, Some(ValueType::Boolean));
        field_type("port = 1.5", PcField::Port, Some(ValueType::Float));
        field_type("health = 1", PcField::Health, Some(ValueType::Integer));
        field_type("health = { target = \"x\" }", PcField::HealthType, None);
        field_type("health = { type = \"url\" }", PcField::HealthTarget, None);
        field_type(
            "health = { type = \"url\", target = \"x\", timeout = true }",
            PcField::HealthTimeout,
            Some(ValueType::Boolean),
        );
        field_type(
            "depends_on = 1",
            PcField::DependsOn,
            Some(ValueType::Integer),
        );
        field_type("startup = 1", PcField::Startup, Some(ValueType::Integer));
        field_type(
            "startup = { retries = true }",
            PcField::StartupRetries,
            Some(ValueType::Boolean),
        );
        field_type(
            "startup = { retry_delay = true }",
            PcField::StartupRetryDelay,
            Some(ValueType::Boolean),
        );
        field_type("restart = 1", PcField::Restart, Some(ValueType::Integer));
        field_type("restart = {}", PcField::RestartPolicy, None);
        field_type(
            "restart = { policy = \"no\", backoff_seconds = \"x\" }",
            PcField::RestartBackoff,
            Some(ValueType::String),
        );
        field_type(
            "restart = { policy = \"no\", max_restarts = 1.5 }",
            PcField::RestartMax,
            Some(ValueType::Float),
        );
    }

    #[test]
    fn env_values_depends_on_items_and_choices_are_checked() {
        assert!(matches!(
            fault(&api("env = { A = 1 }")),
            PcFault::EnvValue { .. }
        ));
        assert!(matches!(
            fault(&api("depends_on = [1]")),
            PcFault::DependsOnItem { item: 0, .. }
        ));
        assert!(matches!(
            fault(&api("health = { type = \"tcp\", target = \"x\" }")),
            PcFault::HealthTypeValue { .. }
        ));
        assert!(matches!(
            fault(&api("restart = { policy = \"never\" }")),
            PcFault::RestartPolicyValue { .. }
        ));
    }

    #[test]
    fn log_and_uptime_probes_are_unsupported_and_say_to_use_url_or_cmd() {
        for kind in ["log", "uptime"] {
            let found = fault(&api(&format!(
                "health = {{ type = \"{kind}\", target = \"x\" }}"
            )));
            assert!(matches!(found, PcFault::HealthUnsupported { .. }));
            assert!(found.to_string().contains("`url` or `cmd`"));
        }
    }

    #[test]
    fn workspace_services_reduce_workspace_dependencies_and_project_services_refuse_them() {
        let text = "[[service]]\nname = \"w\"\ncmd = \"x\"\nscope = \"workspace\"\ndepends_on = [\"workspace/db\"]\n[[service]]\nname = \"db\"\ncmd = \"x\"\nscope = \"workspace\"\n";
        assert_eq!(declarations(text).workspace_services[0].depends_on, ["db"]);
        let found = fault(&api("depends_on = [\"workspace/db\"]"));
        assert_eq!(
            found,
            PcFault::CrossScopeDependsOn {
                name: "api".to_owned(),
                item: "workspace/db".to_owned()
            }
        );
        assert!(found.to_string().contains("bare name"));
        assert!(matches!(
            fault(&text.replace("workspace/db", "other/db")),
            PcFault::CrossScopeDependsOn { .. }
        ));
    }

    #[test]
    fn the_first_fault_in_check_order_wins() {
        let text = "[[service]]\nname = \"a\"\ncmd = \"x\"\ncwd = 1\n[[service]]\nname = 1\n";
        assert!(matches!(
            fault(text),
            PcFault::FieldType {
                field: PcField::Cwd,
                ..
            }
        ));
        let text = "[[service]]\nname = \"a\"\ncmd = \"x\"\nport = true\nenv = 1\n";
        assert!(matches!(
            fault(text),
            PcFault::FieldType {
                field: PcField::Env,
                ..
            }
        ));
    }

    #[test]
    fn each_value_violation_is_reported() {
        let scope = DeclScope::Project;
        let name = || "api".to_owned();
        let cases = [
            (
                "cwd = \"../x\"",
                PcViolation::CwdOutside {
                    scope,
                    name: name(),
                    value: "../x".to_owned(),
                },
            ),
            (
                "port = \"nope\"",
                PcViolation::PortExpression {
                    scope,
                    name: name(),
                    value: "nope".to_owned(),
                },
            ),
            (
                "port = 70000",
                PcViolation::PortRange {
                    scope,
                    name: name(),
                    value: 70000,
                },
            ),
            (
                "health = { type = \"cmd\", target = \"x\", timeout = 0 }",
                PcViolation::HealthTimeout {
                    scope,
                    name: name(),
                    value: 0.0,
                },
            ),
            (
                "startup = { retries = -1 }",
                PcViolation::StartupNegative {
                    scope,
                    name: name(),
                },
            ),
            (
                "restart = { policy = \"no\", max_restarts = -1 }",
                PcViolation::RestartMaxNegative {
                    scope,
                    name: name(),
                    value: -1,
                },
            ),
            (
                "restart = { policy = \"no\", backoff_seconds = -1 }",
                PcViolation::RestartBackoffNegative {
                    scope,
                    name: name(),
                    value: -1.0,
                },
            ),
            (
                "env = { \"A-B\" = \"1\" }",
                PcViolation::EnvKey {
                    scope,
                    name: name(),
                    key: "A-B".to_owned(),
                },
            ),
            (
                "depends_on = [\"api\"]",
                PcViolation::DependsOnSelf {
                    scope,
                    name: name(),
                },
            ),
            (
                "depends_on = [\"zzz\"]",
                PcViolation::DependsOnUnknown {
                    scope,
                    name: name(),
                    dep: "zzz".to_owned(),
                },
            ),
        ];
        for (keys, expected) in cases {
            assert_eq!(violations(&api(keys)), [expected], "{keys}");
        }
        assert_eq!(violations(&api("cwd = \"/srv\"")).len(), 1);
    }

    #[test]
    fn a_duplicate_name_is_reported_once_per_repeat_across_both_lists() {
        let text = "[[service]]\nname = \"a\"\ncmd = \"x\"\n[[service]]\nname = \"a\"\ncmd = \"x\"\nscope = \"workspace\"\n[[service]]\nname = \"a\"\ncmd = \"x\"\n";
        assert_eq!(
            violations(text),
            [
                PcViolation::DuplicateName {
                    name: "a".to_owned()
                },
                PcViolation::DuplicateName {
                    name: "a".to_owned()
                }
            ]
        );
    }

    #[test]
    fn violations_run_per_list_with_values_before_dependencies() {
        let text = "[[service]]\nname = \"p1\"\ncmd = \"x\"\ndepends_on = [\"zz\"]\n[[service]]\nname = \"p2\"\ncmd = \"x\"\nport = 0\n[[service]]\nname = \"w\"\ncmd = \"x\"\nscope = \"workspace\"\nport = 0\n";
        let found = violations(text);
        assert!(matches!(found[0], PcViolation::PortRange { .. }));
        assert!(matches!(found[1], PcViolation::DependsOnUnknown { .. }));
        assert!(matches!(
            found[2],
            PcViolation::PortRange {
                scope: DeclScope::Workspace,
                ..
            }
        ));
        let message = PcDeclarationError::Invalid(found).to_string();
        assert_eq!(message.lines().count(), 4, "{message}");
    }

    #[test]
    fn a_cycle_is_reported_once_with_its_first_node_repeated() {
        let text = "[[service]]\nname = \"a\"\ncmd = \"x\"\ndepends_on = [\"b\"]\n[[service]]\nname = \"b\"\ncmd = \"x\"\ndepends_on = [\"a\"]\n";
        assert_eq!(
            violations(text),
            [PcViolation::DependsOnCycle {
                scope: DeclScope::Project,
                path: vec!["a".to_owned(), "b".to_owned(), "a".to_owned()]
            }]
        );
    }

    #[test]
    fn a_cycle_behind_an_acyclic_prefix_starts_at_its_own_first_node() {
        let text = "[[service]]\nname = \"a\"\ncmd = \"x\"\ndepends_on = [\"b\"]\n[[service]]\nname = \"b\"\ncmd = \"x\"\ndepends_on = [\"c\"]\n[[service]]\nname = \"c\"\ncmd = \"x\"\ndepends_on = [\"b\"]\n";
        assert_eq!(
            violations(text),
            [PcViolation::DependsOnCycle {
                scope: DeclScope::Project,
                path: vec!["b".to_owned(), "c".to_owned(), "b".to_owned()]
            }]
        );
    }

    #[test]
    fn two_violations_are_both_reported_in_check_order() {
        let found = violations(&api("port = 0\nenv = { \"A-B\" = \"1\" }"));
        assert!(matches!(found[0], PcViolation::PortRange { .. }));
        assert!(matches!(found[1], PcViolation::EnvKey { .. }));
    }
}
