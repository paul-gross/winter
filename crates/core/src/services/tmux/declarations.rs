//! The tmux provider's service declarations: their types, and their load from the committed file and its
//! overlay.

use std::fmt;
use std::path::{Path, PathBuf};

use toml::{Table, Value};

use crate::config_model::{config_value, value_type};
use crate::diagnostics::{self, Diagnostics};
use crate::files::ReadFiles;
use crate::services::declarations::{
    DeclScope, Health, HealthKind, Port, Startup, command_alias, interactive_at_launch,
};
use crate::services::provider::{Backend, Declared, ProviderFailure};
use crate::termination::{ConfigValue, ValueType};
use crate::workspace_files::provider_configs;

/// The overlay, beside the committed declaration file.
const OVERLAY: &str = "config.local.toml";

/// The top-level keys whose overlay value replaces the committed one.
const REPLACED: [&str; 4] = [
    "session_prefix",
    "env_file",
    "layout_hook",
    "workspace_layout_hook",
];

/// The command that shows what runs, whatever the declarations say.
const LIST_SESSIONS: &str =
    "tmux -L winter list-sessions -F '#{session_name} #{@winter-workspace}'";

/// What the tmux provider's declaration files declare.
#[derive(Debug, Clone, PartialEq)]
pub struct Declarations {
    /// Overrides the workspace's service prefix in session names.
    pub session_prefix: Option<String>,
    /// Relative to the scope root.
    pub env_file: Option<String>,
    /// Relative to the declaration directory.
    pub layout_hook: Option<String>,
    /// Relative to the declaration directory.
    pub workspace_layout_hook: Option<String>,
    pub logs: LogConfig,
    /// The services of a feature environment, in declaration order.
    pub services: Vec<ServiceDecl>,
    /// The services of the workspace, in declaration order.
    pub workspace_services: Vec<ServiceDecl>,
}

impl Declarations {
    /// The services as the provider declares them: the workspace's, then an environment's.
    pub(crate) fn declared(&self) -> Vec<Declared> {
        let of = |services: &[ServiceDecl], scope: DeclScope| {
            let declare = move |service: &ServiceDecl| Declared {
                name: service.name.clone(),
                scope: scope.into(),
            };
            services.iter().map(declare).collect::<Vec<_>>()
        };
        let mut declared = of(&self.workspace_services, DeclScope::Workspace);
        declared.extend(of(&self.services, DeclScope::Project));
        declared
    }
}

/// `[logs]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogConfig {
    pub rotate_size_bytes: i64,
    pub max_rotations: i64,
    pub retention_seconds: i64,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            rotate_size_bytes: 10_485_760,
            max_rotations: 5,
            retention_seconds: 604_800,
        }
    }
}

/// One `[[service]]`.
#[derive(Debug, Clone, PartialEq)]
pub struct ServiceDecl {
    pub name: String,
    pub target: PaneTarget,
    /// Empty for an interactive service.
    pub cmd: String,
    pub log: LogMode,
    pub health: Option<Health>,
    pub startup: Option<Startup>,
    pub port: Option<Port>,
    /// With one leading `./` removed, and not otherwise normalized.
    pub cwd: Option<String>,
    /// Patterns, as declared.
    pub depends_on: Vec<String>,
    /// `[service.env]`, in declaration order.
    pub env: Vec<(String, String)>,
}

impl ServiceDecl {
    /// Whether the output of the service is captured to a log file.
    pub fn captured(&self) -> bool {
        !interactive_at_launch(&self.cmd) && self.log == LogMode::File
    }
}

/// The pane of a service in the session of its scope, written `<window>.<pane>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneTarget {
    pub window: i64,
    pub pane: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogMode {
    File,
    Pane,
}

/// Why the declarations could not be loaded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeclarationError {
    #[error("{}: no such file", path.display())]
    Missing { path: PathBuf },
    #[error("{}: cannot be read: {cause}", path.display())]
    Read { path: PathBuf, cause: String },
    #[error("{}: is not UTF-8", path.display())]
    NotUtf8 { path: PathBuf },
    #[error("{}: invalid TOML: {cause}", path.display())]
    Toml { path: PathBuf, cause: String },
    /// The first fault of the merged document.
    #[error("{0}")]
    Fault(DeclarationFault),
}

impl DeclarationError {
    /// The failure every action of the provider answers for this error in the workspace at `root`.
    pub(crate) fn failure(&self, root: &Path) -> ProviderFailure {
        let file = match self {
            // A fault is of the merged document, and names neither file as the one that supplied the value.
            Self::Fault(_) => format!(
                "{}, with its {OVERLAY} overlay: ",
                config_path(root).display()
            ),
            Self::Missing { .. } | Self::Read { .. } | Self::NotUtf8 { .. } | Self::Toml { .. } => {
                String::new()
            }
        };
        ProviderFailure {
            exit: 1,
            message: format!("{file}{self}\nFix the named key; `{LIST_SESSIONS}` shows what runs."),
        }
    }
}

/// What is wrong with the merged document. An entry's `index` counts the merged list from 0.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeclarationFault {
    #[error("`session_prefix` must be a non-empty string, not {found}")]
    SessionPrefix { found: ConfigValue },
    #[error("`{key}` has the wrong type: {found}")]
    TopLevelType { key: &'static str, found: ValueType },
    #[error("`[[service]]` entry {index} must be a table, not {found}")]
    EntryNotTable { index: usize, found: ValueType },
    #[error("`[[service]]` entry {index} has no `name`")]
    NameMissing { index: usize },
    #[error("`[[service]]` entry {index}: `name` must be a string, not {found}")]
    NameType { index: usize, found: ValueType },
    #[error("service '{name}' has no `target`")]
    TargetMissing { name: String },
    #[error("service '{name}': `target` must be a string, not {found}")]
    TargetType { name: String, found: ValueType },
    #[error("service '{name}': `target` '{value}' {why}")]
    TargetMalformed {
        name: String,
        value: String,
        why: TargetWhy,
    },
    #[error("service '{name}' has no `{field}`")]
    FieldMissing { name: String, field: Field },
    #[error("service '{name}': `{field}` has the wrong type: {found}")]
    FieldType {
        name: String,
        field: Field,
        found: ValueType,
    },
    #[error("service '{name}': `log` must be \"file\" or \"pane\", not '{value}'")]
    LogValue { name: String, value: String },
    #[error("service '{name}': `log` = \"memory\" is not supported; use \"file\" or \"pane\"")]
    LogMemory { name: String },
    #[error(
        "service '{name}': `health.type` must be \"url\", \"cmd\", \"log\", or \"uptime\", not '{value}'"
    )]
    HealthTypeValue { name: String, value: String },
    #[error("service '{name}': `scope` must be \"project\" or \"workspace\", not {value}")]
    ScopeValue { name: String, value: ConfigValue },
    #[error("service '{name}': item {item} of `depends_on` must be a string, not {found}")]
    DependsOnItem {
        name: String,
        item: usize,
        found: ValueType,
    },
    #[error("service '{name}': `env.{key}` must be a string, not {found}")]
    EnvValue {
        name: String,
        key: String,
        found: ValueType,
    },
    #[error("`logs.{key}` must be an integer, not {found}")]
    LogsKey { key: &'static str, found: ValueType },
}

/// Why a `target` is not `<window>.<pane>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetWhy {
    NotTwoParts,
    NotIntegers,
}

impl fmt::Display for TargetWhy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotTwoParts => "is not \"<window>.<pane>\"",
            Self::NotIntegers => "has a window or pane that is not an integer",
        })
    }
}

/// A key of a `[[service]]` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Cmd,
    Log,
    Health,
    HealthType,
    HealthTarget,
    HealthTimeout,
    Startup,
    StartupRetries,
    StartupRetryDelay,
    Port,
    Cwd,
    DependsOn,
    Env,
}

impl fmt::Display for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Cmd => "cmd",
            Self::Log => "log",
            Self::Health => "health",
            Self::HealthType => "health.type",
            Self::HealthTarget => "health.target",
            Self::HealthTimeout => "health.timeout",
            Self::Startup => "startup",
            Self::StartupRetries => "startup.retries",
            Self::StartupRetryDelay => "startup.retry_delay",
            Self::Port => "port",
            Self::Cwd => "cwd",
            Self::DependsOn => "depends_on",
            Self::Env => "env",
        })
    }
}

/// The committed declaration file of the workspace at `root`.
fn config_path(root: &Path) -> PathBuf {
    let [current, _] = provider_configs(root, Backend::Tmux.name());
    current
}

/// Reads the committed declaration file of the workspace at `root`, which is required, and its overlay, merges
/// the two, and builds the declarations. It reads nothing else.
pub fn load(
    files: &dyn ReadFiles,
    root: &Path,
    diagnostics: &mut Diagnostics<'_>,
) -> Result<Declarations, DeclarationError> {
    let path = config_path(root);
    let overlay_path = path.with_file_name(OVERLAY);
    let Some(mut document) = read(files, &path)? else {
        return Err(DeclarationError::Missing { path });
    };
    let overlay = read(files, &overlay_path)?;

    aliases(&mut document, diagnostics);
    if let Some(mut overlay) = overlay {
        aliases(&mut overlay, diagnostics);
        merge(&mut document, overlay);
    }
    build(&document, diagnostics).map_err(DeclarationError::Fault)
}

/// The document of the file at `path`, or `None` when there is no such file.
fn read(files: &dyn ReadFiles, path: &Path) -> Result<Option<Table>, DeclarationError> {
    let path_of = || path.to_path_buf();
    let bytes = files.read(path).map_err(|error| DeclarationError::Read {
        path: path_of(),
        cause: error.to_string(),
    })?;
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let text =
        String::from_utf8(bytes).map_err(|_| DeclarationError::NotUtf8 { path: path_of() })?;
    toml::from_str(&text)
        .map(Some)
        .map_err(|error| DeclarationError::Toml {
            path: path_of(),
            cause: error.to_string(),
        })
}

/// Applies the `command` alias rule to every `[[service]]` entry of `document`.
fn aliases(document: &mut Table, diagnostics: &mut Diagnostics<'_>) {
    let Some(Value::Array(services)) = document.get_mut("service") else {
        return;
    };
    for entry in services.iter_mut().filter_map(Value::as_table_mut) {
        command_alias(entry, diagnostics);
    }
}

/// Lays `overlay` over the committed `document`. A key the overlay does not merge is not copied.
fn merge(document: &mut Table, mut overlay: Table) {
    for key in REPLACED {
        if let Some(value) = overlay.remove(key) {
            document.insert(key.to_owned(), value);
        }
    }
    if let Some(logs) = overlay.remove("logs") {
        match (document.get_mut("logs"), logs) {
            (Some(Value::Table(committed)), Value::Table(logs)) => committed.extend(logs),
            (_, logs) => {
                document.insert("logs".to_owned(), logs);
            }
        }
    }
    if let Some(services) = overlay.remove("service") {
        // An absent list is the empty one, so that overlay entries of one name merge with each other.
        let committed = document
            .entry("service")
            .or_insert_with(|| Value::Array(Vec::new()));
        match (committed, services) {
            (Value::Array(committed), Value::Array(services)) => {
                merge_services(committed, services);
            }
            (committed, services) => *committed = services,
        }
    }
}

/// Lays the overlay entries over the committed ones, keyed by `name`: an entry of a known name replaces keys of
/// that entry in place, and any other is appended.
fn merge_services(committed: &mut Vec<Value>, overlay: Vec<Value>) {
    for entry in overlay {
        let name = entry.get("name").and_then(Value::as_str);
        // The last entry of a name is the one an overlay entry merges into.
        let known = name.and_then(|name| {
            committed
                .iter()
                .rposition(|held| held.get("name").and_then(Value::as_str) == Some(name))
        });
        match (known.map(|at| &mut committed[at]), entry) {
            (Some(Value::Table(held)), Value::Table(entry)) => merge_entry(held, entry),
            (_, entry) => committed.push(entry),
        }
    }
}

/// Replaces each key of `held` that `entry` has. `env` is merged by its own keys when both hold a table.
fn merge_entry(held: &mut Table, entry: Table) {
    for (key, value) in entry {
        match (held.get_mut(&key), value) {
            (Some(Value::Table(env)), Value::Table(added)) if key == "env" => env.extend(added),
            (_, value) => {
                held.insert(key, value);
            }
        }
    }
}

/// The declarations of the merged document, or the first fault in check order.
fn build(
    document: &Table,
    diagnostics: &mut Diagnostics<'_>,
) -> Result<Declarations, DeclarationFault> {
    let session_prefix = match document.get("session_prefix") {
        None => None,
        Some(Value::String(prefix)) if !prefix.is_empty() => {
            diagnostics::notice(
                diagnostics.err,
                "warning: `session_prefix` is deprecated; set `service_prefix` instead",
            );
            Some(prefix.clone())
        }
        Some(value) => {
            return Err(DeclarationFault::SessionPrefix {
                found: config_value(value),
            });
        }
    };
    let env_file = top_level_string(document, "env_file")?;
    let layout_hook = top_level_string(document, "layout_hook")?;
    let workspace_layout_hook = top_level_string(document, "workspace_layout_hook")?;

    let entries = match document.get("service") {
        None => &[][..],
        Some(Value::Array(entries)) => entries,
        Some(value) => return Err(top_level_type("service", value)),
    };
    let mut services = Vec::new();
    let mut workspace_services = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let (service, scope) = service(index, entry)?;
        match scope {
            DeclScope::Project => services.push(service),
            DeclScope::Workspace => workspace_services.push(service),
        }
    }

    Ok(Declarations {
        session_prefix,
        env_file,
        layout_hook,
        workspace_layout_hook,
        logs: logs(document)?,
        services,
        workspace_services,
    })
}

fn top_level_type(key: &'static str, value: &Value) -> DeclarationFault {
    DeclarationFault::TopLevelType {
        key,
        found: value_type(value),
    }
}

/// The string of the top-level `key`; an empty one reads as absent.
fn top_level_string(
    document: &Table,
    key: &'static str,
) -> Result<Option<String>, DeclarationFault> {
    match document.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok((!text.is_empty()).then(|| text.clone())),
        Some(value) => Err(top_level_type(key, value)),
    }
}

fn logs(document: &Table) -> Result<LogConfig, DeclarationFault> {
    let mut logs = LogConfig::default();
    let table = match document.get("logs") {
        None => return Ok(logs),
        Some(Value::Table(table)) => table,
        Some(value) => return Err(top_level_type("logs", value)),
    };
    for (key, held) in [
        ("rotate_size_bytes", &mut logs.rotate_size_bytes),
        ("max_rotations", &mut logs.max_rotations),
        ("retention_seconds", &mut logs.retention_seconds),
    ] {
        match table.get(key) {
            None => {}
            Some(Value::Integer(number)) => *held = *number,
            Some(value) => {
                return Err(DeclarationFault::LogsKey {
                    key,
                    found: value_type(value),
                });
            }
        }
    }
    Ok(logs)
}

/// The service of the merged entry at `index`, and its scope.
fn service(index: usize, entry: &Value) -> Result<(ServiceDecl, DeclScope), DeclarationFault> {
    let Value::Table(table) = entry else {
        return Err(DeclarationFault::EntryNotTable {
            index,
            found: value_type(entry),
        });
    };
    let name = match table.get("name") {
        None => return Err(DeclarationFault::NameMissing { index }),
        Some(Value::String(name)) if name.is_empty() => {
            return Err(DeclarationFault::NameMissing { index });
        }
        Some(Value::String(name)) => name.as_str(),
        Some(value) => {
            return Err(DeclarationFault::NameType {
                index,
                found: value_type(value),
            });
        }
    };
    let entry = Entry { name, table };

    let target = entry.target()?;
    let cmd = entry.string("cmd", Field::Cmd)?.unwrap_or_default();
    let log = entry.log()?;
    let health = entry.health()?;
    let startup = entry.startup()?;
    let scope = entry.scope()?;
    let port = entry.port()?;
    let cwd = entry
        .string("cwd", Field::Cwd)?
        .map(|cwd| match cwd.strip_prefix("./") {
            Some(rest) => rest.to_owned(),
            None => cwd,
        });
    let depends_on = entry.depends_on()?;
    let env = entry.env()?;

    let service = ServiceDecl {
        name: name.to_owned(),
        target,
        cmd,
        log,
        health,
        startup,
        port,
        cwd,
        depends_on,
        env,
    };
    Ok((service, scope))
}

/// A merged entry whose name has been read, which its faults carry.
struct Entry<'t> {
    name: &'t str,
    table: &'t Table,
}

impl Entry<'_> {
    fn field_type(&self, field: Field, value: &Value) -> DeclarationFault {
        DeclarationFault::FieldType {
            name: self.name.to_owned(),
            field,
            found: value_type(value),
        }
    }

    fn string(&self, key: &str, field: Field) -> Result<Option<String>, DeclarationFault> {
        match self.table.get(key) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(value) => Err(self.field_type(field, value)),
        }
    }

    /// The sub-table `key`.
    fn table_of(&self, key: &str, field: Field) -> Result<Option<&Table>, DeclarationFault> {
        match self.table.get(key) {
            None => Ok(None),
            Some(Value::Table(table)) => Ok(Some(table)),
            Some(value) => Err(self.field_type(field, value)),
        }
    }

    /// The string `key` of `table`, which must be there.
    fn required(&self, table: &Table, key: &str, field: Field) -> Result<String, DeclarationFault> {
        match table.get(key) {
            None => Err(DeclarationFault::FieldMissing {
                name: self.name.to_owned(),
                field,
            }),
            Some(Value::String(text)) => Ok(text.clone()),
            Some(value) => Err(self.field_type(field, value)),
        }
    }

    /// The number of seconds `key` of `table` gives, an integer or a float.
    fn seconds(
        &self,
        table: &Table,
        key: &str,
        field: Field,
    ) -> Result<Option<f64>, DeclarationFault> {
        match table.get(key) {
            None => Ok(None),
            Some(Value::Integer(number)) => Ok(Some(*number as f64)),
            Some(Value::Float(number)) => Ok(Some(*number)),
            Some(value) => Err(self.field_type(field, value)),
        }
    }

    fn target(&self) -> Result<PaneTarget, DeclarationFault> {
        let name = || self.name.to_owned();
        let text = match self.table.get("target") {
            None => return Err(DeclarationFault::TargetMissing { name: name() }),
            Some(Value::String(text)) => text,
            Some(value) => {
                return Err(DeclarationFault::TargetType {
                    name: name(),
                    found: value_type(value),
                });
            }
        };
        let malformed = |why| DeclarationFault::TargetMalformed {
            name: name(),
            value: text.clone(),
            why,
        };
        let (window, pane) = text
            .split_once('.')
            .filter(|(_, pane)| !pane.contains('.'))
            .ok_or_else(|| malformed(TargetWhy::NotTwoParts))?;
        let integer = |part: &str| {
            part.trim()
                .parse::<i64>()
                .map_err(|_| malformed(TargetWhy::NotIntegers))
        };
        Ok(PaneTarget {
            window: integer(window)?,
            pane: integer(pane)?,
        })
    }

    fn log(&self) -> Result<LogMode, DeclarationFault> {
        let name = || self.name.to_owned();
        match self.string("log", Field::Log)?.as_deref() {
            None | Some("file") => Ok(LogMode::File),
            Some("pane") => Ok(LogMode::Pane),
            Some("memory") => Err(DeclarationFault::LogMemory { name: name() }),
            Some(value) => Err(DeclarationFault::LogValue {
                name: name(),
                value: value.to_owned(),
            }),
        }
    }

    fn health(&self) -> Result<Option<Health>, DeclarationFault> {
        let Some(table) = self.table_of("health", Field::Health)? else {
            return Ok(None);
        };
        let kind = self.required(table, "type", Field::HealthType)?;
        let target = self.required(table, "target", Field::HealthTarget)?;
        let timeout = self.seconds(table, "timeout", Field::HealthTimeout)?;
        let kind = match kind.as_str() {
            "url" => HealthKind::Url,
            "cmd" => HealthKind::Cmd,
            "log" => HealthKind::Log,
            "uptime" => HealthKind::Uptime,
            _ => {
                return Err(DeclarationFault::HealthTypeValue {
                    name: self.name.to_owned(),
                    value: kind,
                });
            }
        };
        Ok(Some(Health {
            kind,
            target,
            timeout,
        }))
    }

    fn startup(&self) -> Result<Option<Startup>, DeclarationFault> {
        let Some(table) = self.table_of("startup", Field::Startup)? else {
            return Ok(None);
        };
        let retries = match table.get("retries") {
            None => 0,
            Some(Value::Integer(number)) => *number,
            Some(value) => return Err(self.field_type(Field::StartupRetries, value)),
        };
        let retry_delay = self
            .seconds(table, "retry_delay", Field::StartupRetryDelay)?
            .unwrap_or(2.0);
        Ok(Some(Startup {
            retries,
            retry_delay,
        }))
    }

    fn scope(&self) -> Result<DeclScope, DeclarationFault> {
        match self.table.get("scope") {
            None => Ok(DeclScope::Project),
            Some(Value::String(scope)) if scope == "project" => Ok(DeclScope::Project),
            Some(Value::String(scope)) if scope == "workspace" => Ok(DeclScope::Workspace),
            Some(value) => Err(DeclarationFault::ScopeValue {
                name: self.name.to_owned(),
                value: config_value(value),
            }),
        }
    }

    fn port(&self) -> Result<Option<Port>, DeclarationFault> {
        match self.table.get("port") {
            None => Ok(None),
            Some(Value::Integer(number)) => Ok(Some(Port::Literal(*number))),
            Some(Value::String(expression)) => Ok(Some(Port::Expression(expression.clone()))),
            Some(value) => Err(self.field_type(Field::Port, value)),
        }
    }

    fn depends_on(&self) -> Result<Vec<String>, DeclarationFault> {
        let items = match self.table.get("depends_on") {
            None => return Ok(Vec::new()),
            Some(Value::Array(items)) => items,
            Some(value) => return Err(self.field_type(Field::DependsOn, value)),
        };
        let pattern = |(item, value): (usize, &Value)| match value {
            Value::String(pattern) => Ok(pattern.clone()),
            _ => Err(DeclarationFault::DependsOnItem {
                name: self.name.to_owned(),
                item,
                found: value_type(value),
            }),
        };
        items.iter().enumerate().map(pattern).collect()
    }

    fn env(&self) -> Result<Vec<(String, String)>, DeclarationFault> {
        let Some(table) = self.table_of("env", Field::Env)? else {
            return Ok(Vec::new());
        };
        let variable = |(key, value): (&String, &Value)| match value {
            Value::String(text) => Ok((key.clone(), text.clone())),
            _ => Err(DeclarationFault::EnvValue {
                name: self.name.to_owned(),
                key: key.clone(),
                found: value_type(value),
            }),
        };
        table.iter().map(variable).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::files::MemoryFiles;
    use crate::logging::Log;

    const CONFIG: &str = "/ws/.winter/config/service-tmux/config.toml";
    const LOCAL: &str = "/ws/.winter/config/service-tmux/config.local.toml";

    /// The load of the workspace `/ws` over `files`, and what it wrote.
    fn loaded(files: &MemoryFiles) -> (Result<Declarations, DeclarationError>, String) {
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

    fn declarations(text: &str) -> Declarations {
        loaded(&committed(text)).0.expect("loads")
    }

    fn merged(text: &str, local: &str) -> Declarations {
        loaded(&committed(text).with(LOCAL, local.as_bytes()))
            .0
            .expect("loads")
    }

    fn fault(text: &str) -> DeclarationFault {
        match loaded(&committed(text)).0 {
            Err(DeclarationError::Fault(fault)) => fault,
            other => panic!("{text}: {other:?}"),
        }
    }

    /// A document of one service `api` with `keys` beside its name and target.
    fn api(keys: &str) -> String {
        format!("[[service]]\nname = \"api\"\ntarget = \"0.0\"\n{keys}\n")
    }

    fn field_type(keys: &str, field: Field, found: ValueType) {
        let expected = DeclarationFault::FieldType {
            name: "api".to_owned(),
            field,
            found,
        };
        assert_eq!(fault(&api(keys)), expected, "{keys}");
    }

    fn names(services: &[ServiceDecl]) -> Vec<&str> {
        services
            .iter()
            .map(|service| service.name.as_str())
            .collect()
    }

    fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn an_empty_document_declares_the_defaults() {
        let expected = Declarations {
            session_prefix: None,
            env_file: None,
            layout_hook: None,
            workspace_layout_hook: None,
            logs: LogConfig {
                rotate_size_bytes: 10_485_760,
                max_rotations: 5,
                retention_seconds: 604_800,
            },
            services: Vec::new(),
            workspace_services: Vec::new(),
        };
        assert_eq!(declarations(""), expected);
    }

    #[test]
    fn every_key_is_read() {
        let loaded = declarations(
            r#"
            env_file = ".env"
            layout_hook = "layout.sh"
            workspace_layout_hook = "workspace.sh"
            [logs]
            rotate_size_bytes = 1
            max_rotations = 2
            retention_seconds = 3
            [[service]]
            name = "api"
            target = "1.2"
            cmd = "run"
            log = "pane"
            cwd = "./api"
            port = "WINTER_PORT_BASE + 1"
            depends_on = ["db"]
            env = { B = "2", A = "1" }
            health = { type = "url", target = "http://x", timeout = 3 }
            startup = { retries = 4 }
            [[service]]
            name = "db"
            target = "0.0"
            scope = "workspace"
            port = 5432
            "#,
        );

        assert_eq!(loaded.env_file.as_deref(), Some(".env"));
        assert_eq!(loaded.layout_hook.as_deref(), Some("layout.sh"));
        assert_eq!(
            loaded.workspace_layout_hook.as_deref(),
            Some("workspace.sh")
        );
        assert_eq!(
            loaded.logs,
            LogConfig {
                rotate_size_bytes: 1,
                max_rotations: 2,
                retention_seconds: 3,
            }
        );
        let expected = ServiceDecl {
            name: "api".to_owned(),
            target: PaneTarget { window: 1, pane: 2 },
            cmd: "run".to_owned(),
            log: LogMode::Pane,
            health: Some(Health {
                kind: HealthKind::Url,
                target: "http://x".to_owned(),
                timeout: Some(3.0),
            }),
            startup: Some(Startup {
                retries: 4,
                retry_delay: 2.0,
            }),
            port: Some(Port::Expression("WINTER_PORT_BASE + 1".to_owned())),
            cwd: Some("api".to_owned()),
            depends_on: vec!["db".to_owned()],
            env: pairs(&[("B", "2"), ("A", "1")]),
        };
        assert_eq!(loaded.services, [expected]);
        assert_eq!(names(&loaded.workspace_services), ["db"]);
        let db = &loaded.workspace_services[0];
        assert_eq!(db.port, Some(Port::Literal(5432)));
        assert_eq!((db.cmd.as_str(), db.log), ("", LogMode::File));
    }

    #[test]
    fn declared_seconds_are_read_from_an_integer_or_a_float() {
        for (written, seconds) in [("7", 7.0), ("0.25", 0.25)] {
            let keys = format!(
                "health = {{ type = \"url\", target = \"x\", timeout = {written} }}\n\
                 startup = {{ retry_delay = {written} }}"
            );

            let service = declarations(&api(&keys)).services.remove(0);

            let timeout = service.health.expect("health").timeout;
            assert_eq!(timeout, Some(seconds), "{written}");
            let startup = service.startup.expect("startup");
            assert_eq!(
                (startup.retries, startup.retry_delay),
                (0, seconds),
                "{written}"
            );
        }
    }

    #[test]
    fn empty_env_file_and_hooks_read_as_absent() {
        let loaded =
            declarations("env_file = \"\"\nlayout_hook = \"\"\nworkspace_layout_hook = \"\"");

        assert_eq!(
            (
                loaded.env_file,
                loaded.layout_hook,
                loaded.workspace_layout_hook
            ),
            (None, None, None)
        );
    }

    #[test]
    fn unknown_keys_are_no_fault() {
        let text = format!("other = 1\n[logs]\nmore = true\n{}", api("extra = 1"));

        assert_eq!(names(&declarations(&text).services), ["api"]);
    }

    #[test]
    fn a_service_is_captured_when_it_has_a_command_and_logs_to_a_file() {
        for (keys, captured) in [
            ("cmd = \"run\"", true),
            ("cmd = \"  \"", true),
            ("", false),
            ("cmd = \"run\"\nlog = \"pane\"", false),
        ] {
            assert_eq!(
                declarations(&api(keys)).services[0].captured(),
                captured,
                "{keys}"
            );
        }
    }

    #[test]
    fn no_committed_file_is_missing() {
        for files in [
            MemoryFiles::default(),
            MemoryFiles::default().with(LOCAL, b""),
        ] {
            assert_eq!(
                loaded(&files).0,
                Err(DeclarationError::Missing {
                    path: PathBuf::from(CONFIG)
                })
            );
        }
    }

    #[test]
    fn an_absent_or_empty_overlay_gives_the_committed_document() {
        let text = api("cmd = \"run\"");

        assert_eq!(merged(&text, ""), declarations(&text));
        assert_eq!(declarations(&text).services[0].cmd, "run");
    }

    #[test]
    fn a_failed_read_is_reported_for_the_file() {
        for (files, path) in [
            (
                MemoryFiles::default().failing(CONFIG, io::ErrorKind::PermissionDenied),
                CONFIG,
            ),
            (
                committed("").failing(LOCAL, io::ErrorKind::PermissionDenied),
                LOCAL,
            ),
        ] {
            let Err(DeclarationError::Read { path: named, cause }) = loaded(&files).0 else {
                panic!("{path}: expected a read error");
            };
            assert_eq!(named, PathBuf::from(path));
            assert!(!cause.is_empty());
        }
    }

    #[test]
    fn a_file_that_is_not_utf8_is_named() {
        for (files, path) in [
            (MemoryFiles::default().with(CONFIG, b"\xff"), CONFIG),
            (committed("").with(LOCAL, b"\xff"), LOCAL),
        ] {
            assert_eq!(
                loaded(&files).0,
                Err(DeclarationError::NotUtf8 {
                    path: PathBuf::from(path)
                })
            );
        }
    }

    #[test]
    fn invalid_toml_is_named() {
        for (files, path) in [
            (committed("a ="), CONFIG),
            (committed("").with(LOCAL, b"a ="), LOCAL),
        ] {
            let Err(DeclarationError::Toml { path: named, cause }) = loaded(&files).0 else {
                panic!("{path}: expected a TOML error");
            };
            assert_eq!(named, PathBuf::from(path));
            assert!(!cause.is_empty());
        }
    }

    #[test]
    fn an_overlay_entry_replaces_a_command_in_place() {
        let text = format!(
            "{}[[service]]\nname = \"web\"\ntarget = \"0.1\"\n",
            api("cmd = \"old\"")
        );

        let loaded = merged(&text, "[[service]]\nname = \"api\"\ncmd = \"new\"");

        assert_eq!(names(&loaded.services), ["api", "web"]);
        assert_eq!(loaded.services[0].cmd, "new");
    }

    #[test]
    fn an_overlay_command_alias_replaces_a_committed_cmd_and_the_reverse() {
        let loaded_alias = merged(
            &api("cmd = \"old\""),
            "[[service]]\nname = \"api\"\ncommand = \"new\"",
        );
        let reverse = merged(
            &api("command = \"old\""),
            "[[service]]\nname = \"api\"\ncmd = \"new\"",
        );

        assert_eq!(loaded_alias.services[0].cmd, "new");
        assert_eq!(reverse.services[0].cmd, "new");
    }

    #[test]
    fn each_command_alias_of_either_file_is_warned_of_once() {
        let files = committed(&api("command = \"a\""))
            .with(LOCAL, b"[[service]]\nname = \"api\"\ncommand = \"b\"");

        let (answer, written) = loaded(&files);

        assert_eq!(answer.expect("loads").services[0].cmd, "b");
        assert_eq!(written.lines().count(), 2, "{written}");
    }

    #[test]
    fn env_keeps_committed_keys_in_place_and_appends_new_ones() {
        let loaded = merged(
            &api("env = { A = \"1\", B = \"2\" }"),
            "[[service]]\nname = \"api\"\nenv = { D = \"4\", B = \"two\", C = \"3\" }",
        );

        assert_eq!(
            loaded.services[0].env,
            pairs(&[("A", "1"), ("B", "two"), ("D", "4"), ("C", "3")])
        );
    }

    #[test]
    fn health_and_startup_are_replaced_whole() {
        let loaded = merged(
            &api("health = { type = \"url\", target = \"x\", timeout = 3 }\n\
                  startup = { retries = 4, retry_delay = 9 }"),
            "[[service]]\nname = \"api\"\nhealth = { type = \"cmd\", target = \"y\" }\n\
             startup = { retries = 1 }",
        );

        let service = &loaded.services[0];
        assert_eq!(
            service.health,
            Some(Health {
                kind: HealthKind::Cmd,
                target: "y".to_owned(),
                timeout: None,
            })
        );
        assert_eq!(
            service.startup,
            Some(Startup {
                retries: 1,
                retry_delay: 2.0,
            })
        );
    }

    #[test]
    fn a_new_overlay_entry_is_appended_and_a_later_one_of_its_name_merges_into_it() {
        let local = "[[service]]\nname = \"web\"\ntarget = \"0.1\"\n\
                     [[service]]\nname = \"web\"\ncmd = \"serve\"";
        for text in [api(""), String::new()] {
            let loaded = merged(&text, local);

            let web = loaded.services.last().expect("web");
            assert_eq!(web.cmd, "serve", "{text}");
            assert_eq!(web.target, PaneTarget { window: 0, pane: 1 });
            assert_eq!(
                loaded.services.len(),
                1 + usize::from(!text.is_empty()),
                "{text}"
            );
        }
    }

    #[test]
    fn an_overlay_entry_merges_into_the_last_committed_entry_of_its_name() {
        let text = format!("{}{}", api("cmd = \"a\""), api("cmd = \"b\""));

        let loaded = merged(&text, "[[service]]\nname = \"api\"\ncmd = \"c\"");

        let commands: Vec<_> = loaded.services.iter().map(|s| s.cmd.as_str()).collect();
        assert_eq!(commands, ["a", "c"]);
    }

    #[test]
    fn an_overlay_entry_without_scope_keeps_the_committed_scope() {
        let loaded = merged(
            &api("scope = \"workspace\""),
            "[[service]]\nname = \"api\"\ncmd = \"run\"",
        );

        assert_eq!(names(&loaded.workspace_services), ["api"]);
        assert_eq!(loaded.services, []);
    }

    #[test]
    fn logs_are_merged_per_key() {
        let loaded = merged(
            "[logs]\nrotate_size_bytes = 1\nmax_rotations = 2",
            "[logs]\nmax_rotations = 7",
        );

        assert_eq!(
            loaded.logs,
            LogConfig {
                rotate_size_bytes: 1,
                max_rotations: 7,
                retention_seconds: 604_800,
            }
        );
    }

    #[test]
    fn the_top_level_strings_of_the_overlay_replace_the_committed_ones() {
        let loaded = merged(
            "session_prefix = \"s\"\nenv_file = \"a\"\nlayout_hook = \"b\"\n\
             workspace_layout_hook = \"c\"",
            "session_prefix = \"t\"\nenv_file = \"d\"\nlayout_hook = \"\"\n\
             workspace_layout_hook = \"f\"",
        );

        assert_eq!(loaded.session_prefix.as_deref(), Some("t"));
        assert_eq!(loaded.env_file.as_deref(), Some("d"));
        assert_eq!(loaded.layout_hook, None);
        assert_eq!(loaded.workspace_layout_hook.as_deref(), Some("f"));
    }

    #[test]
    fn an_overlay_value_of_another_type_replaces_the_committed_one() {
        for (local, key, found) in [
            ("logs = 1", "logs", ValueType::Integer),
            ("service = \"x\"", "service", ValueType::String),
        ] {
            let files = committed(&format!("{}[logs]\n", api(""))).with(LOCAL, local.as_bytes());

            assert_eq!(
                loaded(&files).0,
                Err(DeclarationError::Fault(DeclarationFault::TopLevelType {
                    key,
                    found,
                })),
                "{local}"
            );
        }
    }

    #[test]
    fn a_session_prefix_loads_with_one_deprecation_warning() {
        let (answer, written) = loaded(&committed("session_prefix = \"x\""));

        assert_eq!(answer.expect("loads").session_prefix.as_deref(), Some("x"));
        assert_eq!(written.lines().count(), 1, "{written}");
        assert!(written.contains("deprecated"), "{written}");
        assert!(written.contains("service_prefix"), "{written}");
    }

    #[test]
    fn an_empty_or_non_string_session_prefix_is_a_fault() {
        for (text, rendered, found) in [
            ("session_prefix = \"\"", "\"\"", ValueType::String),
            ("session_prefix = 1", "1", ValueType::Integer),
        ] {
            assert_eq!(
                fault(text),
                DeclarationFault::SessionPrefix {
                    found: ConfigValue {
                        text: rendered.to_owned(),
                        found,
                    }
                }
            );
        }
    }

    #[test]
    fn a_top_level_value_of_the_wrong_type_is_a_fault() {
        for (text, key) in [
            ("env_file = 1", "env_file"),
            ("layout_hook = 1", "layout_hook"),
            ("workspace_layout_hook = 1", "workspace_layout_hook"),
            ("service = 1", "service"),
            ("logs = 1", "logs"),
        ] {
            assert_eq!(
                fault(text),
                DeclarationFault::TopLevelType {
                    key,
                    found: ValueType::Integer,
                }
            );
        }
    }

    #[test]
    fn an_entry_or_name_of_the_wrong_shape_is_a_fault() {
        assert_eq!(
            fault("service = [1]"),
            DeclarationFault::EntryNotTable {
                index: 0,
                found: ValueType::Integer,
            }
        );
        for name in ["", "name = \"\""] {
            assert_eq!(
                fault(&format!("{}[[service]]\n{name}", api(""))),
                DeclarationFault::NameMissing { index: 1 },
                "{name}"
            );
        }
        assert_eq!(
            fault("[[service]]\nname = 1"),
            DeclarationFault::NameType {
                index: 0,
                found: ValueType::Integer,
            }
        );
    }

    #[test]
    fn a_target_that_is_absent_or_not_a_string_is_a_fault() {
        assert_eq!(
            fault("[[service]]\nname = \"api\""),
            DeclarationFault::TargetMissing {
                name: "api".to_owned()
            }
        );
        assert_eq!(
            fault("[[service]]\nname = \"api\"\ntarget = 0.1"),
            DeclarationFault::TargetType {
                name: "api".to_owned(),
                found: ValueType::Float,
            }
        );
    }

    fn targeting(target: &str) -> String {
        format!("[[service]]\nname = \"api\"\ntarget = \"{target}\"")
    }

    #[test]
    fn a_malformed_target_is_a_fault() {
        for (target, why) in [
            ("1", TargetWhy::NotTwoParts),
            ("1.2.3", TargetWhy::NotTwoParts),
            ("1_0.0", TargetWhy::NotIntegers),
            ("a.0", TargetWhy::NotIntegers),
            ("0.", TargetWhy::NotIntegers),
            ("0.9223372036854775808", TargetWhy::NotIntegers),
        ] {
            assert_eq!(
                fault(&targeting(target)),
                DeclarationFault::TargetMalformed {
                    name: "api".to_owned(),
                    value: target.to_owned(),
                    why,
                }
            );
        }
    }

    #[test]
    fn target_parts_are_trimmed_and_may_be_signed() {
        for (target, window, pane) in [(" 1 . 2 ", 1, 2), ("+1.-2", 1, -2)] {
            assert_eq!(
                declarations(&targeting(target)).services[0].target,
                PaneTarget { window, pane },
                "{target}"
            );
        }
    }

    #[test]
    fn a_field_of_the_wrong_type_is_a_fault() {
        use ValueType::{Boolean, Integer, String};

        field_type("cmd = 1", Field::Cmd, Integer);
        field_type("log = 1", Field::Log, Integer);
        field_type("health = 1", Field::Health, Integer);
        field_type("health = { type = 1 }", Field::HealthType, Integer);
        field_type(
            "health = { type = \"url\", target = 1 }",
            Field::HealthTarget,
            Integer,
        );
        field_type(
            "health = { type = \"url\", target = \"x\", timeout = true }",
            Field::HealthTimeout,
            Boolean,
        );
        field_type("startup = 1", Field::Startup, Integer);
        field_type(
            "startup = { retries = true }",
            Field::StartupRetries,
            Boolean,
        );
        field_type(
            "startup = { retry_delay = \"1\" }",
            Field::StartupRetryDelay,
            String,
        );
        field_type("port = true", Field::Port, Boolean);
        field_type("cwd = 1", Field::Cwd, Integer);
        field_type("depends_on = \"db\"", Field::DependsOn, String);
        field_type("env = 1", Field::Env, Integer);
    }

    #[test]
    fn a_health_table_without_a_required_key_is_a_fault() {
        for (keys, field) in [
            ("health = { target = \"x\" }", Field::HealthType),
            ("health = { type = \"url\" }", Field::HealthTarget),
        ] {
            assert_eq!(
                fault(&api(keys)),
                DeclarationFault::FieldMissing {
                    name: "api".to_owned(),
                    field,
                }
            );
        }
    }

    #[test]
    fn a_value_outside_a_choice_is_a_fault() {
        let name = || "api".to_owned();

        assert_eq!(
            fault(&api("log = \"memory\"")),
            DeclarationFault::LogMemory { name: name() }
        );
        assert_eq!(
            fault(&api("log = \"disk\"")),
            DeclarationFault::LogValue {
                name: name(),
                value: "disk".to_owned(),
            }
        );
        assert_eq!(
            fault(&api("health = { type = \"tcp\", target = \"x\" }")),
            DeclarationFault::HealthTypeValue {
                name: name(),
                value: "tcp".to_owned(),
            }
        );
        assert_eq!(
            fault(&api("scope = \"env\"")),
            DeclarationFault::ScopeValue {
                name: name(),
                value: ConfigValue {
                    text: "\"env\"".to_owned(),
                    found: ValueType::String,
                },
            }
        );
    }

    #[test]
    fn a_dependency_or_variable_that_is_not_a_string_is_a_fault() {
        assert_eq!(
            fault(&api("depends_on = [\"db\", 1]")),
            DeclarationFault::DependsOnItem {
                name: "api".to_owned(),
                item: 1,
                found: ValueType::Integer,
            }
        );
        assert_eq!(
            fault(&api("env = { A = 1 }")),
            DeclarationFault::EnvValue {
                name: "api".to_owned(),
                key: "A".to_owned(),
                found: ValueType::Integer,
            }
        );
    }

    #[test]
    fn a_logs_key_that_is_not_an_integer_is_a_fault_in_table_order() {
        for (text, key, found) in [
            (
                "[logs]\nmax_rotations = true",
                "max_rotations",
                ValueType::Boolean,
            ),
            (
                "[logs]\nretention_seconds = \"1\"\nrotate_size_bytes = 1.5",
                "rotate_size_bytes",
                ValueType::Float,
            ),
        ] {
            assert_eq!(fault(text), DeclarationFault::LogsKey { key, found });
        }
    }

    #[test]
    fn the_earlier_fault_in_check_order_is_reported() {
        // Each document holds two faults, the later check's written first.
        assert_eq!(
            fault(&format!("logs = 1\n{}", api("env = 1\ncmd = 1"))),
            DeclarationFault::FieldType {
                name: "api".to_owned(),
                field: Field::Cmd,
                found: ValueType::Integer,
            }
        );
        assert!(matches!(
            fault("service = 1\nenv_file = 1"),
            DeclarationFault::TopLevelType {
                key: "env_file",
                ..
            }
        ));
    }

    #[test]
    fn one_leading_dot_slash_is_removed_from_cwd() {
        assert_eq!(
            declarations(&api("cwd = \"././api\"")).services[0]
                .cwd
                .as_deref(),
            Some("./api")
        );
    }

    #[test]
    fn the_failure_names_the_file_the_fault_and_what_shows_the_sessions() {
        let errors = [
            (
                DeclarationError::Missing {
                    path: PathBuf::from(CONFIG),
                },
                "no such file",
            ),
            (
                DeclarationError::Fault(DeclarationFault::LogMemory {
                    name: "api".to_owned(),
                }),
                "service 'api': `log` = \"memory\"",
            ),
        ];
        for (error, fault) in errors {
            let failure = error.failure(Path::new("/ws"));

            assert_eq!(failure.exit, 1);
            for part in [CONFIG, fault, LIST_SESSIONS] {
                assert!(failure.message.contains(part), "{}", failure.message);
            }
        }
    }
}
