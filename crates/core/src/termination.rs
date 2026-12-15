//! How an invocation ends, and the errors an ending carries.

use std::any::Any;
use std::backtrace::Backtrace;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::arguments::SplitError;
use crate::bootstrap::BootstrapError;
use crate::config_edit::CatalogError;
use crate::config_lock::LockError;
use crate::extensions::ManifestError;
use crate::history::HistoryError;
use crate::merge::MergeOptionError;
use crate::provision::{HandlerScope, Stage};
use crate::push::PinnedScopeError;
use crate::ref_tokens::RefTokenError;
use crate::refresh::{PullModeError, ScopeError};
use crate::restack::ChainError;
use crate::scope_env::IndexFault;
use crate::scope_env::resolve::ResolutionError;
use crate::topics::ContextError;
use crate::workspace_files::{CONFIG_FILE, LOCAL_CONFIG_FILE};

/// One value per way an invocation ends.
///
/// Commands return these and write only their result. The process boundary alone writes the final diagnostic of
/// a termination and maps its exit code.
#[derive(Debug)]
pub enum Termination {
    Success,
    /// The command's own result already carries the failure; nothing more is written.
    Reported,
    Usage(Box<UsageError>),
    /// No command was given at the root or in a group; the diagnostic is that node's help.
    BareGroup {
        help: String,
    },
    Command(Box<CommandError>),
    /// `status` could not collect its snapshot.
    StatusCollection(Box<StatusCollectionError>),
    Config(Box<ConfigError>),
    /// A program run on a repository failed; the diagnostic is the message and the details of the call.
    Repo(Box<RepoError>),
    /// The variables of a scope could not be computed.
    Env(Box<EnvError>),
    /// The invocation was given up: a confirmation was declined or could not be answered, or an interrupt ended
    /// the work. `interrupted` tells an interrupt from an answer.
    Aborted {
        interrupted: bool,
    },
    /// The reader closed stdout before the result was written; nothing more is written.
    BrokenPipe,
    /// A service command failed with a code of its own, 1 to 255: that of a failing provider, or 1 for a scope
    /// whose variables could not be computed and for a timed-out wait. Its diagnostic is already written.
    Provider(u8),
    /// An interrupt ended a service command that deferred it; nothing more is written, though what the command
    /// wrote before, such as the diagnostics of earlier polls, stays.
    Interrupted,
    Internal(Box<InternalError>),
}

impl Termination {
    /// The process exit code of this ending.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Success => 0,
            Self::Reported
            | Self::Command(_)
            | Self::Config(_)
            | Self::Repo(_)
            | Self::Env(_)
            | Self::Aborted { .. }
            | Self::BrokenPipe
            | Self::Internal(_) => 1,
            Self::Usage(_) | Self::BareGroup { .. } | Self::StatusCollection(_) => 2,
            Self::Interrupted => 130,
            Self::Provider(code) => *code,
        }
    }

    /// The text the process boundary writes to its error stream, or `None` when nothing more is written.
    ///
    /// A bare group's text is its help, and an aborted run's is the aborted notice. Every other text opens with a
    /// line that starts with the error marker and carries the message; a usage error adds its usage line and the command that prints its help, and a
    /// repo error or the env error of a failed lookup one line for each detail of the failed call that is present.
    pub fn diagnostic(&self) -> Option<String> {
        match self {
            Self::Success
            | Self::Reported
            | Self::BrokenPipe
            | Self::Provider(_)
            | Self::Interrupted => None,
            Self::Usage(error) => Some(error.to_string()),
            Self::BareGroup { help } => Some(help.clone()),
            Self::Command(error) => Some(format!("{ERROR_MARKER}{error}")),
            Self::StatusCollection(error) => Some(format!("{ERROR_MARKER}{error}")),
            Self::Config(error) => Some(format!("{ERROR_MARKER}{error}")),
            Self::Repo(error) => Some(format!("{ERROR_MARKER}{}", error.detailed())),
            Self::Env(error) => Some(format!("{ERROR_MARKER}{}", error.detailed())),
            Self::Aborted { .. } => Some(ABORTED_NOTICE.to_owned()),
            Self::Internal(error) => Some(format!("{ERROR_MARKER}{error}")),
        }
    }

    /// The name of this ending for the `error.type` attribute of a trace span, or `None` for an ending
    /// whose exit code is 0.
    ///
    /// The name is the variant's, as a literal, and never holds anything of the variant's payload. The names
    /// are a closed vocabulary: a new variant adds its name here, and a name is never renamed or given to
    /// another ending.
    pub fn error_type(&self) -> Option<&'static str> {
        match self {
            Self::Success => None,
            Self::Reported => Some("Reported"),
            Self::Usage(_) => Some("Usage"),
            Self::BareGroup { .. } => Some("BareGroup"),
            Self::Command(_) => Some("Command"),
            Self::StatusCollection(_) => Some("StatusCollection"),
            Self::Config(_) => Some("Config"),
            Self::Repo(_) => Some("Repo"),
            Self::Env(_) => Some("Env"),
            Self::Aborted { .. } => Some("Aborted"),
            Self::BrokenPipe => Some("BrokenPipe"),
            Self::Provider(_) => Some("Provider"),
            Self::Interrupted => Some("Interrupted"),
            Self::Internal(_) => Some("Internal"),
        }
    }

    /// How an invocation ends on a write or a flush of stdout that failed with `error`.
    ///
    /// The one classifier of such a failure. A reader that closed the handle is no failure of the program: that
    /// ending has no diagnostic. Every other error is an internal failure that carries it.
    pub fn from_write_error(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::BrokenPipe => Self::BrokenPipe,
            _ => Self::Internal(Box::new(InternalError::unexpected(error))),
        }
    }
}

/// What opens the first line of every error diagnostic.
const ERROR_MARKER: &str = "error: ";

/// The whole diagnostic of an aborted run: the notice the binary also writes when an interrupt ends it.
const ABORTED_NOTICE: &str = "aborted";

/// What a usage diagnostic shows of the command at fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usage {
    /// The usage line of the node, as its `--help` prints it.
    pub line: String,
    /// The command line that prints the node's help: the program, the node's path, and `--help`.
    pub help_command: String,
}

/// A fault in how the command line was written.
///
/// Its text is the whole usage diagnostic, one part per line: the error line with the fault, the usage line of
/// the node at fault, and where to ask for that node's help.
#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    /// Raised by the argument parser. `command_path` is the path parsed before the fault, and `usage` is that
    /// of the node at that path.
    #[error("{}{fault}\n{}\nFor help, run '{}'.", ERROR_MARKER, .usage.line, .usage.help_command)]
    Parse {
        command_path: Vec<String>,
        usage: Usage,
        fault: ParseFault,
    },
    /// A combination of options the command refuses. Rendered as `Parse` is.
    #[error("{}{rule}\n{}\nFor help, run '{}'.", ERROR_MARKER, .usage.line, .usage.help_command)]
    Rule {
        command_path: Vec<String>,
        usage: Usage,
        rule: UsageRule,
    },
}

/// A rule of option combination that a command enforces after parsing.
#[derive(Debug, thiserror::Error)]
pub enum UsageRule {
    #[error("provision clean needs --confirm-clean or --dry-run")]
    UnconfirmedCleanup,
}

/// A selection a command refuses: a pattern, or a combination of the modes it selects by.
#[derive(Debug, thiserror::Error)]
pub enum SelectionError {
    #[error("empty pattern is not allowed")]
    EmptyPattern,
    #[error(
        "invalid pattern {}: this command takes bare names, not '<segment>/<segment>' (no '/')",
        repr(.pattern)
    )]
    NotBareName { pattern: String },
    /// A literal environment name that names no environment; `path` is the directory it would be.
    #[error(
        "no environment named {}: none is registered and {} is not a directory",
        repr(.env),
        .path.display()
    )]
    UnknownEnv { env: String, path: PathBuf },
    #[error("invalid pattern {}: expected <env>/<repo> (one '/' max)", repr(.pattern))]
    NotEnvRepo { pattern: String },
    #[error("--staged and --branch cannot be used together")]
    StagedWithBranch,
}

/// A scope selection of `winter lint` that is refused.
#[derive(Debug, thiserror::Error)]
pub enum LintScopeError {
    /// Two or more of `"a scope name"`, `"--all"`, and `"--changed"`, in that order.
    #[error("{} are mutually exclusive", .given.join(", "))]
    Exclusive { given: Vec<&'static str> },
    #[error("`{name}` matches both a repo and an env — rename one to disambiguate")]
    Ambiguous { name: String },
    /// A standalone repository's name, and the workspace's, included.
    #[error(
        "unknown scope `{name}` — expected a project-repo name, an env name, --all, or --changed"
    )]
    Unknown { name: String },
    /// `cwd` is the invocation directory as given.
    #[error("--changed must run inside a git repository (cwd: {})", .cwd.display())]
    NotInRepository { cwd: PathBuf },
}

/// Why a name cannot address a feature environment.
#[derive(Debug, thiserror::Error)]
pub enum EnvNameError {
    #[error("environment name is empty")]
    Empty,
    #[error(
        "environment name {name:?} holds a '/': an environment is one directory under the workspace root"
    )]
    NotOneComponent { name: String },
    #[error("environment name {name:?} starts with '.'")]
    LeadingDot { name: String },
    #[error("environment name {name:?} is not a valid branch name: {fault}")]
    NotABranchName { name: String, fault: BranchFault },
    #[error("environment name {name:?} is reserved: {location}")]
    Reserved {
        name: String,
        location: ReservedLocation,
    },
}

/// What git refuses in a branch name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BranchFault {
    #[error("it is empty")]
    Empty,
    #[error("it has an empty component")]
    EmptyComponent,
    #[error("a component starts with '.'")]
    LeadingDot,
    #[error("a component ends with '.lock'")]
    LockComponent,
    #[error("it holds '..'")]
    DoubleDot,
    /// A control character, a space, or one of `~ ^ : ? * [ \`.
    #[error("it holds the forbidden character {c:?}")]
    Forbidden { c: char },
    #[error("it holds '@{{'")]
    AtBrace,
    #[error("it is '@'")]
    LoneAt,
    #[error("it ends with '.'")]
    TrailingDot,
    #[error("it ends with '.lock'")]
    LockSuffix,
    #[error("it starts with '-'")]
    LeadingDash,
    #[error("it is 'HEAD'")]
    Head,
}

/// The location under the workspace root, or the scope, that a reserved name would collide with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReservedLocation {
    #[error("'workspace' names the workspace service scope")]
    Workspace,
    #[error("'projects' holds the source checkouts")]
    Projects,
    /// `path` is the location of the standalone, whose first component the name would be.
    #[error("the standalone repository {name} is at {path}")]
    Standalone { name: String, path: String },
}

/// The text of a panic's `payload`: the message of a `&str` or `String` payload, else "a worker panicked".
pub(crate) fn panic_text(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("a worker panicked")
}

/// A float in its shortest round-trip form: an exponent written `e+20` or `e-05`.
pub(crate) fn float_repr(number: f64) -> String {
    if number.is_nan() {
        return "nan".to_owned();
    }
    if number.is_infinite() {
        return if number < 0.0 { "-inf" } else { "inf" }.to_owned();
    }
    let rendered = format!("{number:?}");
    let Some((mantissa, exponent)) = rendered.split_once('e') else {
        return rendered;
    };
    let (sign, digits) = match exponent.strip_prefix('-') {
        Some(digits) => ('-', digits),
        None => ('+', exponent),
    };
    format!("{mantissa}e{sign}{digits:0>2}")
}

/// The value as a quoted string literal: in single quotes, or in double quotes when it holds a
/// single quote and no double quote, with the quote, the backslash, and the non-printable characters escaped.
pub(crate) fn repr(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(value.len() + 2);
    out.push(quote);
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if is_printable(c) => out.push(c),
            c if (c as u32) <= 0xff => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if (c as u32) <= 0xffff => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
    }
    out.push(quote);
    out
}

/// Whether the character is printable, as far as the standard library tells.
fn is_printable(c: char) -> bool {
    !c.is_control()
        && !matches!(c as u32, 0xa0 | 0xad | 0x2028 | 0x2029 | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x206f | 0xfeff)
        && !c.is_whitespace()
        || c == ' '
}

/// Why a key spec of `[keybindings]`, or the leader, does not parse.
#[derive(Debug, thiserror::Error)]
pub enum KeySpecError {
    #[error("empty leader key")]
    EmptyLeader,
    #[error("empty key spec")]
    Empty,
    #[error("unclosed '<' in {}", repr(.spec))]
    Unclosed { spec: String },
    #[error("empty '<>' group in {}", repr(.spec))]
    EmptyGroup { spec: String },
    #[error("unexpected '>' in {}", repr(.spec))]
    UnexpectedClose { spec: String },
    #[error("leader key may not contain <leader>")]
    LeaderInLeader,
    #[error("<leader> may not be combined with modifiers")]
    LeaderWithModifiers,
    #[error("missing key after modifier in {}", repr(.spec))]
    MissingKey { spec: String },
    #[error("unknown key name {} in {}", repr(.name), repr(.spec))]
    UnknownKeyName { name: String, spec: String },
    #[error("unknown modifier {} in {}", repr(.modifier), repr(.spec))]
    UnknownModifier { modifier: String, spec: String },
    #[error("key {} has no one-character lowercase in {}", repr(.name), repr(.spec))]
    Unlowerable { name: String, spec: String },
}

/// What the argument parser refused.
#[derive(Debug, thiserror::Error)]
pub enum ParseFault {
    #[error("unknown command '{name}'")]
    UnknownCommand { name: String },
    #[error("unknown option '{name}'")]
    UnknownOption { name: String },
    #[error("missing argument {metavar}")]
    MissingArgument { metavar: String },
    #[error("option '{option}' requires a value")]
    MissingOptionValue { option: String },
    #[error("invalid value '{value}' for {param}: expected {expected}")]
    InvalidValue {
        param: String,
        value: String,
        expected: String,
    },
    #[error("unexpected argument: {}", quoted(.values))]
    UnexpectedArgument { values: Vec<String> },
    /// A flag or a single-value option given more than once.
    #[error("option '{option}' is given more than once")]
    RepeatedOption { option: String },
    /// An argument of the command line that is not UTF-8. `argument` is its text with each invalid sequence
    /// replaced, and is rendered in quotes with its control characters escaped.
    #[error("argument is not valid UTF-8: {argument:?}")]
    NotUtf8 { argument: String },
}

/// Each value in quotes with its control characters escaped, so that an empty value shows and a value that
/// holds a line break stays on the error line.
fn quoted(values: &[String]) -> String {
    values
        .iter()
        .map(|value| format!("{value:?}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A rule of a command that the invocation violates. Each variant wraps the error of the module that owns the
/// rule.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error(transparent)]
    Space(#[from] crate::space::SpaceError),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error(transparent)]
    Selection(#[from] SelectionError),
    #[error(transparent)]
    Context(#[from] ContextError),
    #[error(transparent)]
    Bootstrap(#[from] BootstrapError),
    #[error(transparent)]
    EnvName(#[from] EnvNameError),
    #[error(transparent)]
    RefToken(#[from] RefTokenError),
    #[error(transparent)]
    Split(#[from] SplitError),
    #[error(transparent)]
    History(#[from] HistoryError),
    #[error(transparent)]
    Scope(#[from] ScopeError),
    #[error(transparent)]
    MergeOptions(#[from] MergeOptionError),
    #[error(transparent)]
    PinnedScope(#[from] PinnedScopeError),
    #[error(transparent)]
    PullMode(#[from] PullModeError),
    #[error(transparent)]
    Chain(#[from] ChainError),
    #[error(transparent)]
    Provision(#[from] ProvisionCommandError),
    #[error(transparent)]
    Lint(#[from] LintScopeError),
    #[error(transparent)]
    Dashboard(#[from] DashboardError),
}

/// Why the dashboard could not run on the terminal.
#[derive(Debug, thiserror::Error)]
pub enum DashboardError {
    #[error("the dashboard needs a terminal")]
    NoTerminal,
    #[error("terminal: {0}")]
    Terminal(#[source] std::io::Error),
}

/// A refusal of `provision` or `provision clean` before any phase starts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProvisionCommandError {
    #[error("--reset and --destroy are mutually exclusive")]
    ResetWithDestroy,
    #[error("--seed requires --stage resource")]
    SeedWithoutResourceStage,
    /// `flag` is `--reset` or `--destroy`.
    #[error("--seed cannot be used with {flag}")]
    SeedWithAction { flag: &'static str },
    #[error("--seed cannot be used with --name")]
    SeedWithName,
    /// `flag` is `--reset` or `--destroy`.
    #[error("{flag} requires --stage or --name")]
    ActionWithoutTarget { flag: &'static str },
    #[error(
        "invalid --name {}: expected <scope>.<name> with both parts non-empty",
        repr(.selector)
    )]
    SelectorShape { selector: String },
    #[error(
        "invalid --name {}: unknown scope {}; expected workspace, feature, or worktree",
        repr(.selector),
        repr(.token)
    )]
    SelectorScope { selector: String, token: String },
    #[error(
        "--name {} matches nothing: no {scope} handler is named {}",
        repr(.selector),
        repr(.name)
    )]
    SelectorUnmatched {
        selector: String,
        scope: HandlerScope,
        name: String,
    },
    #[error(
        "--name {} selects a handler of the {resolved} stage, not of --stage {given}",
        repr(.selector)
    )]
    SelectorStage {
        selector: String,
        resolved: Stage,
        given: Stage,
    },
    #[error(
        "environment {env} does not exist (expected {}); run `winter-workspace env create {env}`",
        .path.display()
    )]
    EnvMissing { env: String, path: PathBuf },
    /// A required-service token of the handler `label`, and of `name` when it has one.
    #[error(
        "handler {label}{}: required service {}: {fault}",
        named(.name),
        repr(.token)
    )]
    ServiceToken {
        label: String,
        name: Option<String>,
        token: String,
        fault: TokenFault,
    },
}

/// What is wrong with one required-service token.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenFault {
    #[error("it must be <scope>/<service> with both parts non-empty")]
    Shape,
    /// A feature scope other than the environment of the phase.
    #[error(
        "it names the environment {}, which is not the one being provisioned",
        repr(.env)
    )]
    OtherEnv { env: String },
    /// A feature scope in a token of a workspace-scope handler.
    #[error(
        "it names the environment {}, and a workspace-scope handler can require workspace services only",
        repr(.env)
    )]
    EnvInWorkspacePhase { env: String },
}

/// What follows a handler's label in a message to name it; nothing for an unnamed handler.
fn named(name: &Option<String>) -> String {
    name.as_deref()
        .map(|name| format!(" named {}", repr(name)))
        .unwrap_or_default()
}

/// Any failure while `status` collects its snapshot: a command error, a configuration error, a repo error, or
/// an unexpected one. Its text is that of the failure.
#[derive(Debug, thiserror::Error)]
#[error("{source}")]
pub struct StatusCollectionError {
    #[source]
    pub source: Box<dyn Error + Send + Sync>,
}

/// A failure to locate, read, write, or accept the workspace configuration.
///
/// A variant carries the values its message names.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("keybindings.leader {} is not a key spec: {reason}", repr(.leader))]
    Leader {
        leader: String,
        #[source]
        reason: KeySpecError,
    },
    #[error("no workspace found: no {} at or above {}", CONFIG_FILE, .start.display())]
    RootNotFound { start: PathBuf },
    #[error("cannot load {}: {cause}", .path.display())]
    FileRead { path: PathBuf, cause: FileCause },
    /// A file that cannot be replaced.
    #[error("cannot write {}: {cause}", .path.display())]
    FileWrite {
        path: PathBuf,
        cause: std::io::Error,
    },
    #[error(transparent)]
    RemovedKey(RemovedKey),
    #[error(transparent)]
    Lock(LockError),
    #[error("{key} does not accept the {value}")]
    InvalidChoice { key: ChoiceKey, value: ConfigValue },
    #[error(
        "envs_per_workspace is {envs_per_workspace}, too small for the {aliases} entries of env_aliases"
    )]
    EnvsPerWorkspaceTooSmall {
        envs_per_workspace: i64,
        aliases: usize,
    },
    #[error(
        "two standalone repositories resolve to the name {name}: the entry with {first} and the entry with {second}"
    )]
    DuplicateStandaloneName {
        name: String,
        first: EntryIdent,
        second: EntryIdent,
    },
    #[error(
        "the workspace prefix {prefix} is also the prefix of the standalone repository {standalone}"
    )]
    PrefixCollision { prefix: String, standalone: String },
    #[error("{} in {file} must be an array, found a value of type {found}", .kind.array_key())]
    RepositoriesNotArray {
        kind: RepoKind,
        file: ConfigFileName,
        found: ValueType,
    },
    #[error("{kind} repository {label}: {fault}")]
    Repository {
        kind: RepoKind,
        label: String,
        fault: RepositoryFault,
    },
    /// A value of a type its key does not accept. `owner` is the repository entry that holds the key, when
    /// one does.
    #[error("{key}{} must be {}, found a value of type {found}", of_owner(.owner), .key.accepted())]
    ValueType {
        key: TypedKey,
        owner: Option<RepoRef>,
        found: ValueType,
    },
    /// An entry of a `vars` table of `[env]`. The message names the entry and holds no literal value of an
    /// entry and no command; of a command entry it can hold the value of the `format` field.
    #[error("env.{band}.vars.{key}: {fault}")]
    EnvVar {
        band: String,
        key: String,
        fault: EnvVarFault,
    },
    #[error("model_tiers.{label}: {fault}")]
    ModelTier {
        label: String,
        fault: ModelTierFault,
    },
    #[error("agent_model_overrides in {file} must be a table, found a value of type {found}")]
    AgentOverridesNotTable {
        file: ConfigFileName,
        found: ValueType,
    },
    #[error("agent_model_overrides.{agent}: {fault}")]
    AgentOverride {
        agent: String,
        fault: AgentOverrideFault,
    },
    #[error(transparent)]
    ProvisionEntry(ProvisionEntryError),
}

/// A way the `[provision]` table of the workspace configuration is malformed. `key` is the sub-target and
/// `index` counts its entries from 0.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProvisionEntryError {
    #[error(
        "[provision] has an unknown sub-target {}: the sub-targets are dependency, resource, and data",
        repr(.key)
    )]
    UnknownSubtarget { key: String },
    #[error("provision.{key} must be an array of tables, found a value of type {found}")]
    NotTableList { key: String, found: ValueType },
    #[error("provision.{key}[{index}] must be a table, found a value of type {found}")]
    NotTable {
        key: String,
        index: usize,
        found: ValueType,
    },
    #[error("provision.{key}[{index}]: unknown keys: {}", listed(.keys))]
    UnknownKeys {
        key: String,
        index: usize,
        keys: Vec<String>,
    },
    #[error(
        "provision.{key}[{index}]: scope is required: workspace, feature-environment, or feature-worktree"
    )]
    MissingScope { key: String, index: usize },
    #[error(
        "provision.{key}[{index}]: scope must be workspace, feature-environment, or feature-worktree, not the {value}"
    )]
    InvalidScope {
        key: String,
        index: usize,
        value: ConfigValue,
    },
    #[error("provision.{key}[{index}]: {field} {fault}")]
    Command {
        key: String,
        index: usize,
        field: CommandField,
        fault: CommandFault,
    },
    #[error("provision.{key}[{index}]: required_services is allowed only under resource and data")]
    RequiredServicesNotAllowed { key: String, index: usize },
    #[error("provision.{key}[{index}]: required_services must be an array of strings")]
    RequiredServicesType { key: String, index: usize },
    #[error(
        "provision.{key}[{index}]: project is allowed only with scope feature-environment, not {scope}"
    )]
    ProjectNotAllowed {
        key: String,
        index: usize,
        scope: String,
    },
    #[error("provision.{key}[{index}]: project must be a non-empty string")]
    ProjectType { key: String, index: usize },
    /// `declared` are the explicit names of the declared project repositories.
    #[error(
        "provision.{key}[{index}]: project {} is not the name of a declared project repository{}",
        repr(.project),
        declared_names(.declared)
    )]
    ProjectUnknown {
        key: String,
        index: usize,
        project: String,
        declared: Vec<String>,
    },
    #[error("provision.{key}[{index}]: name must be a non-empty string")]
    NameType { key: String, index: usize },
    #[error(
        "provision.{key}[{index}]: name {} is already used by another handler of scope {scope}",
        repr(.name)
    )]
    NameDuplicate {
        key: String,
        index: usize,
        name: String,
        scope: String,
    },
}

/// What follows the refusal of a project to list the names it could have been.
fn declared_names(declared: &[String]) -> String {
    if declared.is_empty() {
        "; no project repository declares a name".to_owned()
    } else {
        format!("; the declared names are: {}", listed(declared))
    }
}

/// A key of a `[provision]` entry that holds a command. It renders as the key's name in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandField {
    Apply,
    Destroy,
    Reset,
    Clean,
}

impl fmt::Display for CommandField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Apply => "apply",
            Self::Destroy => "destroy",
            Self::Reset => "reset",
            Self::Clean => "clean",
        })
    }
}

/// What is wrong with a command of a `[provision]` entry. It reads after the name of its field, and `item`
/// counts the items of an array from 0.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandFault {
    #[error("is required")]
    Missing,
    #[error("is an empty string")]
    EmptyString,
    #[error("is an empty array")]
    EmptyList,
    #[error("item {item} must be a string, found a value of type {found}")]
    ItemNotString { item: usize, found: ValueType },
    #[error("item {item} is an empty string")]
    EmptyItem { item: usize },
    #[error("must be a string or an array of strings, found a value of type {found}")]
    WrongType { found: ValueType },
}

/// Why a TOML file could not be loaded.
#[derive(Debug, thiserror::Error)]
pub enum FileCause {
    /// The file exists but cannot be read.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The file was read but is not valid TOML.
    #[error(transparent)]
    Toml(#[from] TomlParseError),
}

/// The TOML parser's own error, with its position.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct TomlParseError(#[from] toml::de::Error);

/// A key the configuration no longer reads. Each message names what replaces the key.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RemovedKey {
    #[error(
        "service_orchestrator is no longer read: configure the service provider in \
         .winter/config/service-<backend>/config.toml instead"
    )]
    ServiceOrchestrator,
    #[error("session_prefix is no longer read: declare service_prefix instead")]
    SessionPrefix,
    #[error(
        "[capabilities] is no longer read: configure the service provider in \
         .winter/config/service-<backend>/config.toml instead"
    )]
    Capabilities,
    /// A `service` key that is anything but an empty array.
    #[error(
        "[[service]] is no longer read: declare services in .winter/config/service-<backend>/config.toml \
         instead"
    )]
    Service,
    /// `keys` are the keys found in the removed table; there are none when the table is empty or the value
    /// is no table.
    #[error(
        "[env.vars] is no longer read: use [env.feature.vars] or [env.workspace.vars] instead{}",
        holding(.keys)
    )]
    EnvVars { keys: Vec<String> },
}

/// A key that accepts one of a closed set of values. It renders as the key's path in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChoiceKey {
    AdoptExtensions,
    DashboardLayout,
    StandaloneMaxRows,
}

impl fmt::Display for ChoiceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::AdoptExtensions => "adopt_extensions",
            Self::DashboardLayout => "tui.dashboard.layout",
            Self::StandaloneMaxRows => "tui.dashboard.standalone_max_rows",
        })
    }
}

/// The array a repository entry belongs to. It renders as `project` or `standalone`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoKind {
    Project,
    Standalone,
}

impl RepoKind {
    /// The key of the array of tables that holds the entries of this kind.
    fn array_key(self) -> &'static str {
        match self {
            Self::Project => "project_repository",
            Self::Standalone => "standalone_repository",
        }
    }
}

impl fmt::Display for RepoKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Project => "project",
            Self::Standalone => "standalone",
        })
    }
}

/// What identifies a repository entry: its name, or its URL when it declares no name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryIdent {
    Name(String),
    Url(String),
}

impl fmt::Display for EntryIdent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(name) => write!(f, "name {name}"),
            Self::Url(url) => write!(f, "url {url}"),
        }
    }
}

/// One repository entry: its kind and the label that tells it from the others of that kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRef {
    pub kind: RepoKind,
    pub label: String,
}

impl fmt::Display for RepoRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} repository {}", self.kind, self.label)
    }
}

/// A key that accepts values of one type. It renders as the key's name in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypedKey {
    GitExcludes,
    Cmd,
    MainBranch,
    Ref,
    Name,
    Url,
    Prefix,
    Path,
    ConfigDir,
    Table(MergedTable),
    GitUser,
    GitUserName,
    GitUserEmail,
}

impl TypedKey {
    /// The type the key accepts, as a message words it.
    fn accepted(self) -> &'static str {
        match self {
            Self::GitExcludes | Self::Cmd => "an array of strings",
            Self::MainBranch
            | Self::Ref
            | Self::Name
            | Self::Url
            | Self::Prefix
            | Self::Path
            | Self::ConfigDir
            | Self::GitUserName
            | Self::GitUserEmail => "a string",
            Self::Table(_) | Self::GitUser => "a table",
        }
    }
}

impl fmt::Display for TypedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::GitExcludes => "git_excludes",
            Self::Cmd => "cmd",
            Self::MainBranch => "main_branch",
            Self::Ref => "ref",
            Self::Name => "name",
            Self::Url => "url",
            Self::Prefix => "prefix",
            Self::Path => "path",
            Self::ConfigDir => "config_dir",
            Self::Table(table) => return table.fmt(f),
            Self::GitUser => "git.user",
            Self::GitUserName => "git.user.name",
            Self::GitUserEmail => "git.user.email",
        })
    }
}

/// A top-level table that the local file merges into the shared one. It renders as the table's key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergedTable {
    Git,
    Keybindings,
    Tui,
    Env,
    ModelTiers,
    AgentModelOverrides,
}

impl fmt::Display for MergedTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Git => "git",
            Self::Keybindings => "keybindings",
            Self::Tui => "tui",
            Self::Env => "env",
            Self::ModelTiers => "model_tiers",
            Self::AgentModelOverrides => "agent_model_overrides",
        })
    }
}

/// One of the two configuration files. It renders as the file's path below the workspace root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigFileName {
    Shared,
    Local,
}

impl fmt::Display for ConfigFileName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Shared => CONFIG_FILE,
            Self::Local => LOCAL_CONFIG_FILE,
        })
    }
}

/// What is wrong with one repository entry.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RepositoryFault {
    #[error("{field} must be a relative path with no `..` segment: {value}")]
    Path { field: PathField, value: String },
    #[error("a standalone repository cannot be nested")]
    StandaloneNested,
    #[error("{key} needs nested = true")]
    NestedOnly { key: NestedOnlyKey },
    #[error("{key} cannot be declared with nested = true")]
    NestedWith { key: NestedExcludedKey },
    #[error("extension = true cannot be declared with nested = true")]
    NestedWithExtensionTrue,
    #[error("extension must be a boolean, not the {value}")]
    Extension { value: ConfigValue },
    #[error("nested must be a boolean, not the {value}")]
    Nested { value: ConfigValue },
    #[error("load must be eager, lazy, or none, not the {value}")]
    Load { value: ConfigValue },
    #[error("entry must be a non-empty array of strings, not the {value}")]
    EntryList { value: ConfigValue },
    #[error("each path of entry must be a non-empty string, not the {value}")]
    EntryPathEmpty { value: ConfigValue },
    #[error("each path of entry must be relative with no `..` segment: {value}")]
    EntryPathEscapes { value: String },
    #[error("envs must be an integer of at least 1, not the {value}")]
    Envs { value: ConfigValue },
    #[error("inherit_local must be an array of non-empty names without `.`, not the {value}")]
    InheritLocal { value: ConfigValue },
}

/// A key of a standalone repository entry that holds a path. It renders as the key's name in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathField {
    Path,
    ConfigDir,
}

impl fmt::Display for PathField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Path => "path",
            Self::ConfigDir => "config_dir",
        })
    }
}

/// A key that only a nested repository entry may declare. It renders as the key's name in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NestedOnlyKey {
    Envs,
    InheritLocal,
}

impl fmt::Display for NestedOnlyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Envs => "envs",
            Self::InheritLocal => "inherit_local",
        })
    }
}

/// A key that a nested repository entry may not declare. It renders as the key's name in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NestedExcludedKey {
    Load,
    Entry,
}

impl fmt::Display for NestedExcludedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Load => "load",
            Self::Entry => "entry",
        })
    }
}

/// What is wrong with one entry of a `vars` table of `[env]`. No variant carries a literal value of an entry
/// or a command; `InvalidFormat` carries the value of the `format` field of a command entry.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvVarFault {
    #[error("a value of type {found} is not supported")]
    UnsupportedType { found: ValueType },
    #[error("unknown fields in the command entry: {}", listed(.fields))]
    UnknownFields { fields: Vec<String> },
    /// A key that is no variable name.
    #[error("the key must be a variable name, matching ^[A-Za-z_][A-Za-z0-9_]*$")]
    InvalidKey,
    /// A command entry under a key that starts with `WINTER_`.
    #[error("a command entry cannot be declared under a WINTER_ key")]
    ManagedName,
    #[error("a command entry needs a non-empty command")]
    MissingCommand,
    #[error("format must be raw, dotenv, or json, not the {value}")]
    InvalidFormat { value: ConfigValue },
    #[error("shell must be a boolean, found a value of type {found}")]
    ShellNotBoolean { found: ValueType },
    #[error("exports must be an array of strings")]
    ExportsNotStringList,
}

/// What is wrong with one label of `[model_tiers]`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelTierFault {
    #[error("must be a table of vendors, found a value of type {found}")]
    NotVendorTable { found: ValueType },
    #[error("unknown vendor {vendor}")]
    UnknownVendor { vendor: String },
    /// A model id that is not a string, or is the empty string.
    #[error("the model id of {vendor} must be a non-empty string, found a value of type {found}")]
    ModelIdNotString { vendor: String, found: ValueType },
    #[error("names no vendor")]
    NoVendor,
}

/// What is wrong with one agent of `[agent_model_overrides]`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentOverrideFault {
    /// `known` are the labels of the effective tier table.
    #[error("unknown tier {label}; the tiers are: {}", listed(.known))]
    UnknownTier { label: String, known: Vec<String> },
    #[error("the value is empty")]
    EmptyValue,
    #[error("must be a tier label or a table of vendors, found a value of type {found}")]
    WrongType { found: ValueType },
    #[error("unknown vendor {vendor}")]
    UnknownVendor { vendor: String },
    #[error("names no vendor")]
    NoVendor,
    #[error("the model id of {vendor} is not valid")]
    VendorModelId { vendor: String },
    #[error("{vendor} must be a model id or a profile table, found a value of type {found}")]
    VendorValueType { vendor: String, found: ValueType },
    #[error("unknown keys in the profile of {vendor}: {}", listed(.keys))]
    UnknownProfileKeys { vendor: String, keys: Vec<String> },
    #[error("model in the profile of {vendor} is not valid")]
    ProfileModel { vendor: String },
    #[error("effort in the profile of {vendor} is not valid")]
    ProfileEffort { vendor: String },
    #[error("the profile of {vendor} sets neither model nor effort")]
    ProfileEmpty { vendor: String },
}

/// A value of a configuration file: its TOML text and its type. It renders as the type and then the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigValue {
    pub text: String,
    pub found: ValueType,
}

impl fmt::Display for ConfigValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.found, self.text)
    }
}

/// The type of a TOML value. It renders as TOML's own name of the type, in lower case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueType {
    Boolean,
    Integer,
    Float,
    String,
    Array,
    Table,
    Datetime,
}

impl fmt::Display for ValueType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Boolean => "boolean",
            Self::Integer => "integer",
            Self::Float => "float",
            Self::String => "string",
            Self::Array => "array",
            Self::Table => "table",
            Self::Datetime => "datetime",
        })
    }
}

/// The values of a list, separated by a comma and a space.
fn listed(values: &[String]) -> String {
    values.join(", ")
}

/// What follows the message of the removed `[env.vars]` to name the keys found there; nothing when there are
/// none.
fn holding(keys: &[String]) -> String {
    if keys.is_empty() {
        String::new()
    } else {
        format!("; it holds {}", listed(keys))
    }
}

/// What follows a key in a message to name the repository entry that holds it; nothing for a key of the
/// document itself.
fn of_owner(owner: &Option<RepoRef>) -> String {
    owner
        .as_ref()
        .map(|owner| format!(" of the {owner}"))
        .unwrap_or_default()
}

/// A failed operation on a repository: what failed, and the call that failed with each detail that is known.
///
/// Its text is the message alone. The diagnostic of its ending adds the details.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct RepoError {
    pub message: RepoMessage,
    /// The program that was run.
    pub program: Option<String>,
    /// The first argument of the program.
    pub subcommand: Option<String>,
    /// The arguments after the subcommand.
    pub args: Vec<String>,
    /// The working directory of the call.
    pub cwd: Option<PathBuf>,
    /// The exit code of the program, or minus the number of the signal that ended it.
    pub exit: Option<i32>,
    /// What the program wrote to its stderr, without the blank space around it.
    pub stderr: Option<String>,
}

impl RepoError {
    /// The message, then one indented line for each detail that is present: the command line, the working
    /// directory, the exit, which tells the signal that ended the program from an exit code, and the stderr.
    fn detailed(&self) -> String {
        let mut lines = vec![self.message.to_string()];
        let command: Vec<&str> = self
            .program
            .iter()
            .chain(&self.subcommand)
            .chain(&self.args)
            .map(String::as_str)
            .collect();
        if self.program.is_some() || self.subcommand.is_some() {
            lines.push(format!("  $ {}", command.join(" ")));
        }
        lines.extend(call_details(
            self.cwd.as_deref(),
            self.exit,
            self.stderr.as_deref(),
        ));
        lines.join("\n")
    }
}

/// One indented line for each detail of a failed call that is present: the working directory, the exit, which
/// tells the signal that ended the program from an exit code, and the stderr.
pub(crate) fn call_details(
    cwd: Option<&Path>,
    exit: Option<i32>,
    stderr: Option<&str>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(cwd) = cwd {
        lines.push(format!("  cwd: {}", cwd.display()));
    }
    match exit {
        Some(exit) if exit < 0 => lines.push(format!(
            "  exit {exit} (killed by signal {})",
            exit.unsigned_abs()
        )),
        Some(exit) => lines.push(format!("  exit {exit}")),
        None => {}
    }
    if let Some(stderr) = stderr {
        lines.push(format!("  stderr: {stderr}"));
    }
    lines
}

/// Why the variables of a scope could not be computed. No variant carries a resolved value or a rendered
/// command.
#[derive(Debug, Clone, thiserror::Error)]
pub enum EnvError {
    #[error("unknown scope {}: no env by that name is registered", repr(.scope))]
    UnknownScope { scope: String },
    #[error("scope {} has the recorded index {index}: {fault}", repr(.scope))]
    RecordedIndex {
        scope: String,
        index: i64,
        fault: IndexFault,
    },
    #[error(transparent)]
    Resolution(#[from] ResolutionError),
    /// A lookup was interrupted. This is not [`Termination::Env`]: the invocation ends as aborted.
    #[error("interrupted")]
    Interrupted,
}

impl EnvError {
    /// The message, and for a failed lookup one line for each detail of its call that is present.
    pub(crate) fn detailed(&self) -> String {
        match self {
            Self::Resolution(ResolutionError::Lookup(error)) => error.detailed(),
            _ => self.to_string(),
        }
    }
}

/// A hook failure, retaining rendered operating-system causes for clonable repository errors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HookError {
    #[error("{0}")]
    Manifest(ManifestError),
    #[error("hook {hook} resolves outside the extension")]
    EscapesExtension { hook: String },
    #[error("hook {hook} not found at {}", .path.display())]
    NotFound { hook: String, path: PathBuf },
    #[error("hook {hook} is not executable")]
    NotExecutable { hook: String },
    #[error("hook {name} could not be started: {cause}")]
    Spawn { name: String, cause: String },
    #[error("hook {name} output could not be read: {cause}")]
    Read { name: String, cause: String },
    #[error("hook {name} exited with code {code}")]
    Exit { name: String, code: i32 },
}

/// What a repo error reports. A caller matches the variant, never the text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RepoMessage {
    #[error("{0}")]
    Hook(HookError),
    #[error("{0}")]
    Manifest(ManifestError),
    /// A git call made for `operation` on the repository `repo` failed.
    #[error("{operation} failed for {repo}")]
    GitFailure {
        operation: GitOperation,
        repo: String,
    },
    #[error("unresolvable ref {} at {}: not a branch, tag, or commit SHA", repr(.r#ref), .path.display())]
    UnresolvableRef { r#ref: String, path: PathBuf },
    #[error(
        "refusing to re-pin {}: working tree has uncommitted changes; commit or stash first (or run `winter-workspace fetch --standalone` to sync refs)",
        repr(.name)
    )]
    DirtyRePin { name: String },
    #[error("standalone repo {} has no `ref` configured — nothing to update", repr(.name))]
    NotPinned { name: String },
    #[error("no pinned standalone repo named {}", repr(.name))]
    NoPinnedNamed { name: String },
    #[error("no standalone repo named {}", repr(.name))]
    NoStandaloneNamed { name: String },
    #[error("cannot fingerprint {name}: {} does not exist", .path.display())]
    MissingCheckout { name: String, path: PathBuf },
    #[error("no `url` declared in config; cannot clone")]
    NoUrl { name: String },
    #[error("cannot reconcile {name}: {} is not the top of a git work tree", .path.display())]
    NotARepository { name: String, path: PathBuf },
    /// `found` is `None` when the checkout sets no `remote.origin.url`.
    #[error(
        "cannot reconcile {name}: {} was declared with url {declared}, but {}",
        .path.display(),
        origin(.found)
    )]
    OriginMismatch {
        name: String,
        path: PathBuf,
        declared: String,
        found: Option<String>,
    },
    #[error("`{command}` exited with code {returncode}")]
    CommandFailed {
        name: String,
        command: String,
        returncode: i32,
    },
    /// `cause` is the text of the error that kept the command from starting.
    #[error("`{command}` — {cause}")]
    CommandNotStarted {
        name: String,
        command: String,
        cause: String,
    },
    /// `path` is the location of the checkout, which has no `.git` that names an exclude file.
    #[error("could not locate .git/info/exclude at {}", .path.display())]
    NoExcludeFile { name: String, path: PathBuf },
    #[error("refusing to clone {name} into {}: {reason}", .path.display())]
    UnsafeLocation {
        name: String,
        path: PathBuf,
        reason: UnsafeReason,
    },
    /// `path` is where the source checkout of the project `name` would be.
    #[error("source checkout missing at {}. Run `winter-workspace setup` first.", .path.display())]
    SourceCheckoutMissing { name: String, path: PathBuf },
    /// `path` is the checkout of the repository `name`, and git does not take it for a repository of its own.
    #[error("checkout at {} is not a git repository", .path.display())]
    CheckoutNotARepository { name: String, path: PathBuf },
    /// `path` exists and is not a worktree of the source checkout of the project `name`.
    #[error("{} is not a worktree of the source checkout of {name}", .path.display())]
    NotAWorktreeOf { name: String, path: PathBuf },
    #[error("set-upstream-to {upstream} failed at {}: HEAD is detached", .path.display())]
    HeadDetached {
        name: String,
        path: PathBuf,
        upstream: String,
    },
    #[error("expected '<remote>/<branch>', got {upstream}")]
    BadUpstream { name: String, upstream: String },
    #[error("env directory not found at {}", .path.display())]
    EnvDirectoryMissing { name: String, path: PathBuf },
    /// `entries` name what holds the uncommitted work.
    #[error(
        "refusing to destroy — dirty worktrees: {}. Re-run with --force to bypass.",
        listed(.entries)
    )]
    Dirty { env: String, entries: Vec<String> },
    /// `path` is the env directory; `cause` is the text of the error that kept it from being listed.
    #[error("cannot list the env directory {}: {cause}", .path.display())]
    InventoryUnreadable {
        env: String,
        path: PathBuf,
        cause: String,
    },
    /// `path` is the env directory; `failed` name the worktrees that could not be removed.
    #[error(
        "keeping {} and its index: {} could not be removed",
        .path.display(),
        listed(.failed)
    )]
    WorktreesKept {
        env: String,
        path: PathBuf,
        failed: Vec<String>,
    },
    /// `repos` name the projects whose nested workspace could not be read.
    #[error(
        "refusing to destroy — cannot read nested workspace: {}; keeping the env.",
        listed(.repos)
    )]
    NestedUnreadable { env: String, repos: Vec<String> },
    /// `entries` name what holds the unpushed work.
    #[error(
        "refusing to destroy — unpushed work in nested workspaces: {}. It would be deleted with the worktree; to keep it, commit and push it or move it out of the worktree first, or re-run with --force to delete it.",
        listed(.entries)
    )]
    NestedUnpushed { env: String, entries: Vec<String> },
    /// `phase` is the one whose failure `--strict` made the end of the destroy.
    #[error("aborting destroy — {phase} failed and --strict was set")]
    StrictAbort { env: String, phase: StrictPhase },
    /// `stage` is `data` or `resource`.
    #[error("provision teardown of {stage}: {cause}")]
    ProvisionTeardown {
        env: String,
        stage: String,
        cause: ProvisionCause,
    },
    #[error("aborting destroy — a nested env could not be destroyed; keeping the env.")]
    NestedEnvNotDestroyed { env: String },
    #[error(
        "aborting destroy — a nested workspace's services could not be stopped; keeping the env."
    )]
    NestedServicesNotStopped { env: String },
    /// `own` is the workspace this invocation resolved; `root` is the nested workspace it was to run.
    #[error(
        "this winter-workspace resolved workspace {}, which an enclosing nested call already runs in; refusing to run the nested workspace at {} from it",
        .own.display(),
        .root.display()
    )]
    OwnRootOnChain { own: PathBuf, root: PathBuf },
    #[error(
        "nested workspace at {} is already being run by an enclosing winter-workspace call; refusing to re-enter it",
        .root.display()
    )]
    RootOnChain { root: PathBuf },
    #[error(
        "nested workspace at {} has no .winter/config.toml; refusing to run winter-workspace there",
        .root.display()
    )]
    NoNestedConfig { root: PathBuf },
    #[error("`winter-workspace status --json` failed in the nested workspace at {}", .root.display())]
    NestedStatusFailed { root: PathBuf },
    /// `cause` is the text of the error that kept the output from being read.
    #[error(
        "`winter-workspace status --json` in the nested workspace at {} did not write JSON: {cause}",
        .root.display()
    )]
    NestedStatusNotJson { root: PathBuf, cause: String },
    /// `detail` names the field and what it held.
    #[error(
        "`winter-workspace status --json` in the nested workspace at {} wrote an unexpected document: {detail}",
        .root.display()
    )]
    NestedStatusShape { root: PathBuf, detail: String },
    /// `reported` is `None` when the status document names no workspace root.
    #[error(
        "winter-workspace in {} resolved {}, not the nested workspace; refusing to run it",
        .root.display(),
        resolved(.reported)
    )]
    NestedRootMismatch {
        root: PathBuf,
        reported: Option<String>,
    },
    /// `path` is a configuration file of the nested workspace that could not be read or looked at, is not valid
    /// TOML, or holds a value the other file cannot be layered over; `cause` tells which.
    #[error("nested workspace config {} cannot be loaded: {cause}", .path.display())]
    NestedConfigUnreadable { path: PathBuf, cause: String },
    /// `cause` is the text of the error that kept the command from starting.
    #[error("`{command}` could not start in {}", .root.display())]
    NestedNotStarted {
        command: String,
        root: PathBuf,
        cause: String,
    },
    /// The ports the nested workspace of `repo` needs for `env` exceed its slice of the env band. `used` is that
    /// need and `available` the size of the slice; `per_env` is the nested workspace's `ports_per_env`;
    /// `outer_ports_per_env` is split into `slices`; `raise_to` is the outer `ports_per_env` that would fit;
    /// `envs_fit` is the `envs` setting that would fit, `None` when none would.
    #[error(
        "nested workspace {} needs {used} ports for env {} ((envs_per_workspace + 1) x ports_per_env of {per_env}), but its slice of the outer env band holds only {available} (outer ports_per_env of {outer_ports_per_env} split into {slices} equal slices, the first for the parent's own services). Raise the outer `ports_per_env` to at least {raise_to}{}",
        repr(.repo),
        repr(.env),
        delegation_alternative(*.envs_fit)
    )]
    DelegationRefused {
        repo: String,
        env: String,
        used: i64,
        available: i64,
        per_env: i64,
        outer_ports_per_env: i64,
        slices: i64,
        raise_to: i64,
        envs_fit: Option<i64>,
    },
    /// A value delegated to the nested workspace of `repo` for `env` is outside the range of an integer;
    /// `cause` tells which.
    #[error("nested workspace {} cannot be delegated to for env {}: {cause}", repr(.repo), repr(.env))]
    DelegationOverflow {
        repo: String,
        env: String,
        cause: String,
    },
    #[error("nested `{command}` exited with code {returncode}")]
    NestedCommandFailed { command: String, returncode: i32 },
    #[error("{} is not a git worktree", .path.display())]
    NotAGitWorktree { path: PathBuf },
    /// The space kind `kind` of an extension's `[excludes]` resolves to the workspace root, which no exclude
    /// rule may name.
    #[error(
        "[excludes] space kind {kind} resolves to the workspace root; it is kept out of the exclude lines"
    )]
    ExcludeSpaceKindIsRoot { kind: String },
    /// `line` is the first line of the output of `git clean` that the strict parse could not place.
    #[error("git clean output not recognised at {}: {line}", .path.display())]
    UnrecognisedClean { path: PathBuf, line: String },
}

/// The workspace a nested `winter` resolved, as a root mismatch names it.
fn resolved(reported: &Option<String>) -> String {
    match reported {
        Some(root) => format!("workspace {root}"),
        None => "no workspace".to_owned(),
    }
}

/// How a refused delegation ends: the second remedy, beside raising the outer `ports_per_env`.
fn delegation_alternative(envs_fit: Option<i64>) -> String {
    match envs_fit {
        Some(envs) => {
            format!(", or set `envs = {envs}` or fewer on its [[project_repository]] entry.")
        }
        None => ", or lower the nested workspace's `ports_per_env`.".to_owned(),
    }
}

/// What a checkout's `remote.origin.url` is, as the end of an origin mismatch.
fn origin(found: &Option<String>) -> String {
    match found {
        Some(url) => format!("its remote.origin.url is {url}"),
        None => "no remote.origin.url is set".to_owned(),
    }
}

/// The phase of a destroy whose failure `--strict` turns into the end of the destroy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StrictPhase {
    #[error("provision teardown")]
    ProvisionTeardown,
    #[error("on_env_destroy hook")]
    Hook,
}

/// Why a stage of a provision teardown failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProvisionCause {
    /// `[provision]`, or what the run read, could not be used.
    #[error("config error: {0}")]
    Config(String),
    /// The stage's phase did not end `ok`; `stop` is why it ended before its plan did.
    #[error("failed with status '{status}'{}", stop.as_ref().map(|stop| format!(": {stop}")).unwrap_or_default())]
    Status {
        status: String,
        stop: Option<String>,
    },
}

/// Why a location is refused for a clone.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnsafeReason {
    #[error("outside the workspace")]
    OutsideWorkspace,
    #[error("reserved directory")]
    ReservedDirectory,
    /// `name` is that of what the location overlaps.
    #[error("overlaps {name}")]
    Overlaps { name: String },
}

/// What a git call that failed was made for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitOperation {
    /// The read of the state of a working tree.
    StatusProbe,
    /// The count of the commits a checkout is ahead of and behind the main branch of its remote.
    MainAheadBehindProbe,
    /// The read of the commit graph a checkout holds.
    CommitHistoryProbe,
    /// The read of the commit `HEAD` names.
    Head,
    /// The switch of a checkout to a branch or a commit.
    Checkout,
    /// The fetch of the commits and refs of a remote.
    Fetch,
    /// The stash of the changes of a working tree.
    StashPush,
    /// The restore of the changes a stash holds.
    StashPop,
    /// The write of the tree of the tracked content of a checkout.
    ContentTree,
    /// The read of the state of the tracked files of a checkout.
    TrackedStatus,
    /// The clone of a remote into a directory.
    Clone,
    /// The read or write of git configuration.
    Config,
    /// The lookup of the exclude file of a repository.
    ExcludeLocate,
    /// The read of the top directory of a work tree.
    Toplevel,
    /// The read of the URL of the remote `origin`.
    OriginUrl,
    /// The read of the commits no remote-tracking branch holds.
    LocalOnly,
    /// The read of the stashes of a repository.
    StashList,
    /// The read of whether a local branch exists.
    BranchExists,
    /// The addition of a worktree.
    WorktreeAdd,
    /// The read of the worktrees of a repository.
    WorktreeList,
    /// The read of the git directory the worktrees of a repository share.
    CommonDir,
    /// The read of the branch of a worktree and of what it tracks.
    Tracking,
    /// The write of what a branch tracks.
    SetUpstream,
    /// The removal of a worktree.
    WorktreeRemove,
    /// The read of the upstream a branch has configured.
    UpstreamProbe,
    /// The removal of the upstream of a branch.
    UnsetUpstream,
    /// The fast-forward of a source checkout to the main branch of its remote.
    SourceSync,
    /// The integration of a target ref into a checkout.
    Integrate,
    /// The abort of a merge or rebase that conflicted.
    Abort,
    /// The push of the commits of a checkout to a remote.
    Push,
    /// The read of the destination a branch tracks.
    TrackingRead,
    /// The count of the commits a checkout is ahead of what it tracks.
    TrackingAheadProbe,
    /// The fast-forward of a local branch to what was pushed.
    LocalFastForward,
    /// The read of the work of a checkout that no remote holds.
    LocalWorkProbe,
    /// The count of the commits a checkout is ahead of and behind what it tracks.
    TrackingAheadBehindProbe,
    /// The read of the changes of a checkout.
    Diff,
    /// The count of the commits a branch is ahead of the main branch of its remote.
    BranchAheadProbe,
    /// The count of the commits a move of a pointer would leave behind.
    AbandonmentProbe,
    /// The read of the untracked files of a working tree and of the files a ref would write over them.
    UntrackedProbe,
    /// The move of the pointer of a checkout to a commit.
    Reset,
    /// The listing or the removal of the untracked content of a working tree.
    Clean,
    /// The replay of the commits of a branch onto a new base.
    Rebase,
}

impl fmt::Display for GitOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::StatusProbe => "status probe",
            Self::MainAheadBehindProbe => "main-branch ahead/behind probe",
            Self::CommitHistoryProbe => "commit-history probe",
            Self::Head => "head read",
            Self::Checkout => "checkout",
            Self::Fetch => "fetch",
            Self::StashPush => "stash push",
            Self::StashPop => "stash pop",
            Self::ContentTree => "tracked-content tree",
            Self::TrackedStatus => "tracked-files status",
            Self::Clone => "clone",
            Self::Config => "git config",
            Self::ExcludeLocate => "exclude file lookup",
            Self::Toplevel => "work tree top read",
            Self::OriginUrl => "origin URL read",
            Self::LocalOnly => "local-only commit probe",
            Self::StashList => "stash list",
            Self::BranchExists => "local branch probe",
            Self::WorktreeAdd => "worktree add",
            Self::WorktreeList => "worktree list",
            Self::CommonDir => "common git directory read",
            Self::Tracking => "tracking read",
            Self::SetUpstream => "upstream write",
            Self::WorktreeRemove => "worktree removal",
            Self::UpstreamProbe => "upstream probe",
            Self::UnsetUpstream => "upstream removal",
            Self::SourceSync => "source checkout sync",
            Self::Integrate => "integration",
            Self::Abort => "abort of a merge or rebase",
            Self::Push => "push",
            Self::TrackingRead => "tracking read",
            Self::TrackingAheadProbe => "tracking-ahead probe",
            Self::LocalFastForward => "local fast-forward",
            Self::LocalWorkProbe => "local-work probe",
            Self::TrackingAheadBehindProbe => "tracking ahead/behind probe",
            Self::Diff => "diff",
            Self::BranchAheadProbe => "branch ahead probe",
            Self::AbandonmentProbe => "abandonment probe",
            Self::UntrackedProbe => "untracked probe",
            Self::Reset => "reset",
            Self::Clean => "clean",
            Self::Rebase => "rebase",
        })
    }
}

/// A failure with no other class, and any panic.
///
/// The backtrace is a public field of each variant: the process boundary reads it from there.
#[derive(Debug)]
pub enum InternalError {
    Unexpected {
        source: Box<dyn Error + Send + Sync>,
        backtrace: Backtrace,
    },
    Panic {
        message: String,
        backtrace: Backtrace,
    },
}

impl InternalError {
    /// The one constructor of an unexpected failure: it captures the backtrace.
    pub(crate) fn unexpected(source: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        Self::Unexpected {
            source: source.into(),
            backtrace: Backtrace::capture(),
        }
    }
}

impl fmt::Display for InternalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unexpected { source, .. } => source.fmt(f),
            Self::Panic { message, .. } => f.write_str(message),
        }
    }
}

impl Error for InternalError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Unexpected { source, .. } => Some(source.as_ref()),
            Self::Panic { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_messages_keep_typed_causes_equality_and_text() {
        let cases = [
            (
                HookError::Manifest(ManifestError::File {
                    cause: "unreadable".into(),
                }),
                "cannot read winter-ext.toml: unreadable",
            ),
            (
                HookError::EscapesExtension {
                    hook: "on_env_init".into(),
                },
                "hook on_env_init resolves outside the extension",
            ),
            (
                HookError::NotFound {
                    hook: "on_env_init".into(),
                    path: "/ext/missing".into(),
                },
                "hook on_env_init not found at /ext/missing",
            ),
            (
                HookError::NotExecutable {
                    hook: "on_env_init".into(),
                },
                "hook on_env_init is not executable",
            ),
            (
                HookError::Spawn {
                    name: "on_env_init".into(),
                    cause: "spawn cause".into(),
                },
                "hook on_env_init could not be started: spawn cause",
            ),
            (
                HookError::Read {
                    name: "on_env_init".into(),
                    cause: "read cause".into(),
                },
                "hook on_env_init output could not be read: read cause",
            ),
            (
                HookError::Exit {
                    name: "on_env_init".into(),
                    code: -9,
                },
                "hook on_env_init exited with code -9",
            ),
        ];
        fn equal_clone<T: Clone + Eq + std::fmt::Debug>(value: &T) {
            assert_eq!(value, &value.clone());
        }
        for (cause, text) in cases {
            equal_clone(&cause);
            assert_eq!(cause.to_string(), text);
            let message = RepoMessage::Hook(cause.clone());
            equal_clone(&message);
            assert_eq!(message.to_string(), text);
            assert!(matches!(message, RepoMessage::Hook(actual) if actual == cause));
        }
    }

    fn usage_of_index() -> Usage {
        Usage {
            line: "Usage: winter-workspace env index [OPTIONS] <NAME>".to_owned(),
            help_command: "winter-workspace env index --help".to_owned(),
        }
    }

    fn usage_with(fault: ParseFault) -> UsageError {
        UsageError::Parse {
            command_path: vec!["env".to_owned(), "index".to_owned()],
            usage: usage_of_index(),
            fault,
        }
    }

    fn usage() -> UsageError {
        usage_with(ParseFault::UnknownOption {
            name: "--nope".to_owned(),
        })
    }

    /// One fault of each variant, with a text its error line has to carry.
    fn faults() -> Vec<(ParseFault, &'static str)> {
        vec![
            (
                ParseFault::UnknownCommand {
                    name: "nope".to_owned(),
                },
                "nope",
            ),
            (
                ParseFault::UnknownOption {
                    name: "--nope".to_owned(),
                },
                "--nope",
            ),
            (
                ParseFault::MissingArgument {
                    metavar: "<NAME>".to_owned(),
                },
                "<NAME>",
            ),
            (
                ParseFault::MissingOptionValue {
                    option: "--tail".to_owned(),
                },
                "--tail",
            ),
            (
                ParseFault::InvalidValue {
                    param: "--tail".to_owned(),
                    value: "many".to_owned(),
                    expected: "a number".to_owned(),
                },
                "many",
            ),
            (
                ParseFault::UnexpectedArgument {
                    values: vec!["extra".to_owned()],
                },
                "\"extra\"",
            ),
            (
                ParseFault::RepeatedOption {
                    option: "--json".to_owned(),
                },
                "--json",
            ),
            (
                ParseFault::NotUtf8 {
                    argument: "na\u{fffd}me".to_owned(),
                },
                "\"na\u{fffd}me\"",
            ),
        ]
    }

    fn root_not_found() -> ConfigError {
        ConfigError::RootNotFound {
            start: PathBuf::from("/somewhere/below"),
        }
    }

    fn status_collection() -> StatusCollectionError {
        StatusCollectionError {
            source: Box::new(std::io::Error::other("disk on fire")),
        }
    }

    fn unknown_scope() -> EnvError {
        EnvError::UnknownScope {
            scope: "alpha".to_owned(),
        }
    }

    fn panic() -> InternalError {
        InternalError::Panic {
            message: "index out of range".to_owned(),
            backtrace: Backtrace::disabled(),
        }
    }

    fn failed_status() -> RepoError {
        RepoError {
            message: RepoMessage::GitFailure {
                operation: GitOperation::StatusProbe,
                repo: "api".to_owned(),
            },
            program: Some("git".to_owned()),
            subcommand: Some("status".to_owned()),
            args: vec!["--porcelain=v2".to_owned(), "-z".to_owned()],
            cwd: Some(PathBuf::from("/ws/alpha/api")),
            exit: Some(128),
            stderr: Some("fatal: not a git repository".to_owned()),
        }
    }

    #[test]
    fn a_termination_is_at_most_four_words_wide() {
        assert!(
            std::mem::size_of::<Termination>() <= 4 * std::mem::size_of::<usize>(),
            "{} bytes",
            std::mem::size_of::<Termination>()
        );
    }

    #[test]
    fn exit_codes_follow_the_class_of_the_ending() {
        assert_eq!(Termination::Success.exit_code(), 0);
        assert_eq!(Termination::Reported.exit_code(), 1);
        assert_eq!(Termination::Usage(Box::new(usage())).exit_code(), 2);
        assert_eq!(
            Termination::BareGroup {
                help: "help".to_owned()
            }
            .exit_code(),
            2
        );
        assert_eq!(
            Termination::Config(Box::new(root_not_found())).exit_code(),
            1
        );
        assert_eq!(Termination::Repo(Box::new(failed_status())).exit_code(), 1);
        assert_eq!(Termination::Internal(Box::new(panic())).exit_code(), 1);
    }

    #[test]
    fn an_ending_has_an_error_type_exactly_when_its_exit_code_is_not_0() {
        let one_of_every_variant = [
            Termination::Success,
            Termination::Reported,
            Termination::Usage(Box::new(usage())),
            Termination::BareGroup {
                help: "help".to_owned(),
            },
            Termination::Command(Box::new(CommandError::Catalog(CatalogError::NotFound {
                kind: crate::RepositoryKind::Project,
                name: "docs".to_owned(),
            }))),
            Termination::StatusCollection(Box::new(status_collection())),
            Termination::Config(Box::new(root_not_found())),
            Termination::Repo(Box::new(failed_status())),
            Termination::Env(Box::new(unknown_scope())),
            Termination::Aborted { interrupted: false },
            Termination::BrokenPipe,
            Termination::Provider(3),
            Termination::Interrupted,
            Termination::Internal(Box::new(panic())),
        ];

        let mut names = Vec::new();
        for termination in &one_of_every_variant {
            let name = termination.error_type();
            assert_eq!(
                name.is_none(),
                termination.exit_code() == 0,
                "{termination:?}"
            );
            names.extend(name);
        }

        assert_eq!(
            names,
            [
                "Reported",
                "Usage",
                "BareGroup",
                "Command",
                "StatusCollection",
                "Config",
                "Repo",
                "Env",
                "Aborted",
                "BrokenPipe",
                "Provider",
                "Interrupted",
                "Internal"
            ]
        );
    }

    #[test]
    fn the_error_type_of_an_ending_holds_nothing_of_its_payload() {
        for fault in faults().into_iter().map(|(fault, _)| fault) {
            assert_eq!(
                Termination::Usage(Box::new(usage_with(fault))).error_type(),
                Some("Usage")
            );
        }
    }

    #[test]
    fn an_env_ending_exits_1_with_its_own_error_type() {
        let ending = Termination::Env(Box::new(unknown_scope()));

        assert_eq!(ending.exit_code(), 1);
        assert_eq!(ending.error_type(), Some("Env"));
    }

    #[test]
    fn an_unknown_scope_says_no_env_by_that_name_is_registered() {
        assert_eq!(
            Termination::Env(Box::new(unknown_scope()))
                .diagnostic()
                .as_deref(),
            Some("error: unknown scope 'alpha': no env by that name is registered")
        );
    }

    #[test]
    fn a_recorded_index_error_names_the_scope_the_index_and_the_fault() {
        let cases = [
            (IndexFault::Reserved, "reserved for the workspace scope"),
            (
                IndexFault::Buffer,
                "the buffer slot, which is never assigned",
            ),
            (IndexFault::OutsideLayout, "outside the index layout"),
        ];

        for (fault, expected) in cases {
            let error = EnvError::RecordedIndex {
                scope: "alpha".to_owned(),
                index: 41,
                fault,
            };

            let text = error.to_string();

            assert!(
                text.starts_with("scope 'alpha' has the recorded index 41: "),
                "{text}"
            );
            assert!(text.contains(expected), "{text}");
        }
    }

    #[test]
    fn success_and_reported_have_no_diagnostic() {
        assert_eq!(Termination::Success.diagnostic(), None);
        assert_eq!(Termination::Reported.diagnostic(), None);
    }

    #[test]
    fn an_aborted_run_exits_1_with_the_aborted_notice_and_its_own_error_type() {
        for interrupted in [false, true] {
            let ending = Termination::Aborted { interrupted };

            assert_eq!(ending.exit_code(), 1);
            assert_eq!(ending.diagnostic().as_deref(), Some("aborted"));
            assert_eq!(ending.error_type(), Some("Aborted"));
        }
    }

    #[test]
    fn a_broken_pipe_exits_1_and_has_no_diagnostic() {
        assert_eq!(Termination::BrokenPipe.exit_code(), 1);
        assert_eq!(Termination::BrokenPipe.diagnostic(), None);
    }

    #[test]
    fn a_provider_ending_exits_with_the_providers_code_and_has_no_diagnostic() {
        for code in [1, 3, 143, 255] {
            let ending = Termination::Provider(code);

            assert_eq!(ending.exit_code(), code);
            assert_eq!(ending.diagnostic(), None);
            assert_eq!(ending.error_type(), Some("Provider"));
        }
    }

    #[test]
    fn an_interrupted_ending_exits_130_and_has_no_diagnostic() {
        assert_eq!(Termination::Interrupted.exit_code(), 130);
        assert_eq!(Termination::Interrupted.diagnostic(), None);
        assert_eq!(Termination::Interrupted.error_type(), Some("Interrupted"));
    }

    #[test]
    fn a_failed_write_to_a_handle_the_reader_closed_is_a_broken_pipe() {
        let termination =
            Termination::from_write_error(std::io::Error::from(std::io::ErrorKind::BrokenPipe));

        assert!(
            matches!(termination, Termination::BrokenPipe),
            "{termination:?}"
        );
    }

    #[test]
    fn a_failed_write_of_any_other_kind_is_an_internal_failure_that_carries_the_error() {
        for kind in [
            std::io::ErrorKind::StorageFull,
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::Other,
        ] {
            let termination =
                Termination::from_write_error(std::io::Error::new(kind, "the device is full"));

            let Termination::Internal(error) = &termination else {
                panic!("{kind:?}: expected an internal failure, got {termination:?}");
            };
            assert!(
                matches!(**error, InternalError::Unexpected { .. }),
                "{kind:?}: {error:?}"
            );
            let source = error.source().expect("a source");
            let source = source
                .downcast_ref::<std::io::Error>()
                .expect("the write error");
            assert_eq!(source.kind(), kind);
            assert_eq!(termination.exit_code(), 1, "{kind:?}");
            assert_eq!(
                termination.diagnostic().as_deref(),
                Some("error: the device is full"),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn bare_group_diagnostic_is_its_help() {
        let help = "Usage: winter-workspace <COMMAND>\n".to_owned();

        assert_eq!(
            Termination::BareGroup { help: help.clone() }.diagnostic(),
            Some(help)
        );
    }

    #[test]
    fn root_not_found_diagnostic_names_the_start_path() {
        let diagnostic = Termination::Config(Box::new(root_not_found()))
            .diagnostic()
            .expect("a diagnostic");

        assert!(diagnostic.contains("/somewhere/below"), "{diagnostic}");
    }

    #[test]
    fn a_usage_diagnostic_is_the_error_line_the_usage_line_and_the_help_command_in_that_order() {
        for (fault, carried) in faults() {
            let name = format!("{fault:?}");
            let usage = usage_of_index();

            let diagnostic = Termination::Usage(Box::new(usage_with(fault)))
                .diagnostic()
                .expect("a diagnostic");

            let lines: Vec<&str> = diagnostic.lines().collect();
            let [error_line, usage_line, help_line] = lines.as_slice() else {
                panic!("{name}: expected three lines, got {diagnostic:?}");
            };
            assert!(error_line.starts_with(ERROR_MARKER), "{name}: {diagnostic}");
            assert!(error_line.contains(carried), "{name}: {diagnostic}");
            assert_eq!(*usage_line, usage.line, "{name}");
            assert!(
                help_line.contains("winter-workspace env index --help"),
                "{name}: {diagnostic}"
            );
        }
    }

    #[test]
    fn unexpected_arguments_are_each_quoted_and_stay_on_the_error_line() {
        let diagnostic = Termination::Usage(Box::new(usage_with(ParseFault::UnexpectedArgument {
            values: vec!["two".to_owned(), String::new(), "a\nb".to_owned()],
        })))
        .diagnostic()
        .expect("a diagnostic");

        let lines: Vec<&str> = diagnostic.lines().collect();
        assert_eq!(lines.len(), 3, "{diagnostic:?}");
        assert!(lines[0].ends_with(r#""two" "" "a\nb""#), "{diagnostic}");
    }

    #[test]
    fn an_argument_that_is_not_utf_8_is_quoted_and_stays_on_the_error_line() {
        let diagnostic = Termination::Usage(Box::new(usage_with(ParseFault::NotUtf8 {
            argument: "a\nb\u{fffd}".to_owned(),
        })))
        .diagnostic()
        .expect("a diagnostic");

        let lines: Vec<&str> = diagnostic.lines().collect();
        assert_eq!(lines.len(), 3, "{diagnostic:?}");
        assert!(lines[0].ends_with("\"a\\nb\u{fffd}\""), "{diagnostic}");
    }

    #[test]
    fn every_other_error_ending_starts_with_the_error_marker() {
        let command =
            Termination::Command(Box::new(CommandError::Catalog(CatalogError::NotFound {
                kind: crate::RepositoryKind::Project,
                name: "docs".to_owned(),
            })));
        let config = Termination::Config(Box::new(root_not_found()));
        let unexpected = Termination::Internal(Box::new(InternalError::unexpected(
            std::io::Error::other("disk on fire"),
        )));
        let panicked = Termination::Internal(Box::new(panic()));

        for (termination, carried) in [
            (command, "docs"),
            (config, "/somewhere/below"),
            (unexpected, "disk on fire"),
            (panicked, "index out of range"),
        ] {
            let diagnostic = termination.diagnostic().expect("a diagnostic");

            assert!(diagnostic.starts_with(ERROR_MARKER), "{diagnostic}");
            assert!(diagnostic.contains(carried), "{diagnostic}");
            assert_eq!(diagnostic.lines().count(), 1, "{diagnostic}");
        }
    }

    #[test]
    fn the_text_of_a_repo_error_is_its_message_alone() {
        assert_eq!(failed_status().to_string(), "status probe failed for api");
        let counted = RepoMessage::GitFailure {
            operation: GitOperation::MainAheadBehindProbe,
            repo: "web".to_owned(),
        };
        assert_eq!(
            counted.to_string(),
            "main-branch ahead/behind probe failed for web"
        );
        for (operation, text) in [
            (
                GitOperation::CommitHistoryProbe,
                "commit-history probe failed for api",
            ),
            (
                GitOperation::ContentTree,
                "tracked-content tree failed for api",
            ),
            (
                GitOperation::TrackedStatus,
                "tracked-files status failed for api",
            ),
        ] {
            let message = RepoMessage::GitFailure {
                operation,
                repo: "api".to_owned(),
            };
            assert_eq!(message.to_string(), text);
        }
    }

    #[test]
    fn a_repo_diagnostic_is_the_error_line_and_then_each_detail_of_the_call() {
        let diagnostic = Termination::Repo(Box::new(failed_status())).diagnostic();

        assert_eq!(
            diagnostic.as_deref(),
            Some(
                "error: status probe failed for api\n\
                 \x20 $ git status --porcelain=v2 -z\n\
                 \x20 cwd: /ws/alpha/api\n\
                 \x20 exit 128\n\
                 \x20 stderr: fatal: not a git repository"
            )
        );
    }

    #[test]
    fn a_repo_diagnostic_leaves_out_each_detail_that_is_absent() {
        let bare = RepoError {
            program: None,
            subcommand: None,
            args: Vec::new(),
            cwd: None,
            exit: None,
            stderr: None,
            ..failed_status()
        };

        assert_eq!(
            Termination::Repo(Box::new(bare)).diagnostic().as_deref(),
            Some("error: status probe failed for api")
        );
    }

    #[test]
    fn a_repo_diagnostic_tells_a_signal_from_an_exit_code() {
        let killed = RepoError {
            exit: Some(-9),
            ..failed_status()
        };

        let diagnostic = Termination::Repo(Box::new(killed))
            .diagnostic()
            .expect("a diagnostic");

        assert!(
            diagnostic.contains("\n  exit -9 (killed by signal 9)\n"),
            "{diagnostic}"
        );
    }

    #[test]
    fn the_constructor_of_an_unexpected_failure_keeps_its_source() {
        let error = InternalError::unexpected(std::io::Error::other("disk on fire"));

        assert!(matches!(error, InternalError::Unexpected { .. }));
        assert_eq!(error.to_string(), "disk on fire");
        assert!(error.source().is_some());
    }

    fn value(text: &str, found: ValueType) -> ConfigValue {
        ConfigValue {
            text: text.to_owned(),
            found,
        }
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    /// The name of the variant. The match has no catch-all arm, so a variant added to the enum does not
    /// compile until it is named here.
    fn variant_of(error: &ConfigError) -> &'static str {
        match error {
            ConfigError::Leader { .. } => "Leader",
            ConfigError::RootNotFound { .. } => "RootNotFound",
            ConfigError::FileRead { .. } => "FileRead",
            ConfigError::FileWrite { .. } => "FileWrite",
            ConfigError::RemovedKey(_) => "RemovedKey",
            ConfigError::Lock(_) => "Lock",
            ConfigError::InvalidChoice { .. } => "InvalidChoice",
            ConfigError::EnvsPerWorkspaceTooSmall { .. } => "EnvsPerWorkspaceTooSmall",
            ConfigError::DuplicateStandaloneName { .. } => "DuplicateStandaloneName",
            ConfigError::PrefixCollision { .. } => "PrefixCollision",
            ConfigError::RepositoriesNotArray { .. } => "RepositoriesNotArray",
            ConfigError::Repository { .. } => "Repository",
            ConfigError::ValueType { .. } => "ValueType",
            ConfigError::EnvVar { .. } => "EnvVar",
            ConfigError::ModelTier { .. } => "ModelTier",
            ConfigError::AgentOverridesNotTable { .. } => "AgentOverridesNotTable",
            ConfigError::AgentOverride { .. } => "AgentOverride",
            ConfigError::ProvisionEntry(_) => "ProvisionEntry",
        }
    }

    fn repository(fault: RepositoryFault) -> ConfigError {
        ConfigError::Repository {
            kind: RepoKind::Project,
            label: "docs".to_owned(),
            fault,
        }
    }

    fn env_var(fault: EnvVarFault) -> ConfigError {
        ConfigError::EnvVar {
            band: "feature".to_owned(),
            key: "API_TOKEN".to_owned(),
            fault,
        }
    }

    fn model_tier(fault: ModelTierFault) -> ConfigError {
        ConfigError::ModelTier {
            label: "quick".to_owned(),
            fault,
        }
    }

    fn agent_override(fault: AgentOverrideFault) -> ConfigError {
        ConfigError::AgentOverride {
            agent: "reviewer".to_owned(),
            fault,
        }
    }

    /// Configuration errors of the variants that carry a key, a file, a repository, or a fault, each with the
    /// texts its message has to hold: one per value the error carries.
    fn keyed_config_errors() -> Vec<(ConfigError, Vec<&'static str>)> {
        vec![
            (
                ConfigError::FileWrite {
                    path: PathBuf::from("/ws/.winter/config.toml"),
                    cause: std::io::Error::other("no room on the device"),
                },
                vec!["/ws/.winter/config.toml", "no room on the device"],
            ),
            (
                ConfigError::RemovedKey(RemovedKey::ServiceOrchestrator),
                vec![
                    "service_orchestrator",
                    ".winter/config/service-<backend>/config.toml",
                ],
            ),
            (
                ConfigError::RemovedKey(RemovedKey::SessionPrefix),
                vec!["session_prefix", "service_prefix"],
            ),
            (
                ConfigError::RemovedKey(RemovedKey::Capabilities),
                vec![
                    "capabilities",
                    ".winter/config/service-<backend>/config.toml",
                ],
            ),
            (
                ConfigError::RemovedKey(RemovedKey::Service),
                vec![
                    "[[service]]",
                    ".winter/config/service-<backend>/config.toml",
                ],
            ),
            (
                ConfigError::RemovedKey(RemovedKey::EnvVars {
                    keys: strings(&["API_TOKEN", "REGION"]),
                }),
                vec![
                    "[env.vars]",
                    "API_TOKEN",
                    "REGION",
                    "[env.feature.vars]",
                    "[env.workspace.vars]",
                ],
            ),
            (
                ConfigError::RemovedKey(RemovedKey::EnvVars { keys: Vec::new() }),
                vec!["[env.vars]", "[env.feature.vars]", "[env.workspace.vars]"],
            ),
            (
                ConfigError::InvalidChoice {
                    key: ChoiceKey::AdoptExtensions,
                    value: value("\"some\"", ValueType::String),
                },
                vec!["adopt_extensions", "\"some\"", "string"],
            ),
            (
                ConfigError::InvalidChoice {
                    key: ChoiceKey::DashboardLayout,
                    value: value("7", ValueType::Integer),
                },
                vec!["tui.dashboard.layout", "7", "integer"],
            ),
            (
                ConfigError::DuplicateStandaloneName {
                    name: "tools".to_owned(),
                    first: EntryIdent::Name("tools".to_owned()),
                    second: EntryIdent::Url("https://fixture.invalid/tools.git".to_owned()),
                },
                vec![
                    "the name tools",
                    "with name tools",
                    "url https://fixture.invalid/tools.git",
                ],
            ),
            (
                ConfigError::PrefixCollision {
                    prefix: "wsx".to_owned(),
                    standalone: "tools".to_owned(),
                },
                vec!["wsx", "tools"],
            ),
            (
                ConfigError::RepositoriesNotArray {
                    kind: RepoKind::Project,
                    file: ConfigFileName::Shared,
                    found: ValueType::Table,
                },
                vec!["project_repository", ".winter/config.toml", "table"],
            ),
            (
                ConfigError::RepositoriesNotArray {
                    kind: RepoKind::Standalone,
                    file: ConfigFileName::Local,
                    found: ValueType::Boolean,
                },
                vec![
                    "standalone_repository",
                    ".winter/config.local.toml",
                    "boolean",
                ],
            ),
            (
                ConfigError::Repository {
                    kind: RepoKind::Standalone,
                    label: "tools".to_owned(),
                    fault: RepositoryFault::Path {
                        field: PathField::ConfigDir,
                        value: "../outside".to_owned(),
                    },
                },
                vec!["standalone", "tools", "config_dir", "../outside"],
            ),
            (
                repository(RepositoryFault::Path {
                    field: PathField::Path,
                    value: "/abs".to_owned(),
                }),
                vec!["project", "docs", "path", "/abs"],
            ),
            (
                repository(RepositoryFault::StandaloneNested),
                vec!["project", "docs", "nested"],
            ),
            (
                repository(RepositoryFault::NestedOnly {
                    key: NestedOnlyKey::InheritLocal,
                }),
                vec!["project", "docs", "inherit_local"],
            ),
            (
                repository(RepositoryFault::NestedWith {
                    key: NestedExcludedKey::Entry,
                }),
                vec!["project", "docs", "entry"],
            ),
            (
                repository(RepositoryFault::NestedWithExtensionTrue),
                vec!["project", "docs", "extension"],
            ),
            (
                repository(RepositoryFault::Extension {
                    value: value("\"yes\"", ValueType::String),
                }),
                vec!["project", "docs", "extension", "\"yes\"", "string"],
            ),
            (
                repository(RepositoryFault::Nested {
                    value: value("1", ValueType::Integer),
                }),
                vec!["project", "docs", "nested", "1", "integer"],
            ),
            (
                repository(RepositoryFault::Load {
                    value: value("\"soon\"", ValueType::String),
                }),
                vec!["project", "docs", "load", "\"soon\"", "string"],
            ),
            (
                repository(RepositoryFault::EntryList {
                    value: value("[]", ValueType::Array),
                }),
                vec!["project", "docs", "entry", "[]", "array"],
            ),
            (
                repository(RepositoryFault::EntryPathEmpty {
                    value: value("2.5", ValueType::Float),
                }),
                vec!["project", "docs", "entry", "2.5", "float"],
            ),
            (
                repository(RepositoryFault::EntryPathEscapes {
                    value: "../skills".to_owned(),
                }),
                vec!["project", "docs", "entry", "../skills"],
            ),
            (
                repository(RepositoryFault::Envs {
                    value: value("true", ValueType::Boolean),
                }),
                vec!["project", "docs", "envs", "true", "boolean"],
            ),
            (
                repository(RepositoryFault::InheritLocal {
                    value: value("{ a = 1 }", ValueType::Table),
                }),
                vec!["project", "docs", "inherit_local", "{ a = 1 }", "table"],
            ),
            (
                ConfigError::ValueType {
                    key: TypedKey::MainBranch,
                    owner: None,
                    found: ValueType::Datetime,
                },
                vec!["main_branch", "datetime"],
            ),
            (
                ConfigError::ValueType {
                    key: TypedKey::Cmd,
                    owner: Some(RepoRef {
                        kind: RepoKind::Standalone,
                        label: "#3".to_owned(),
                    }),
                    found: ValueType::Integer,
                },
                vec!["cmd", "standalone", "#3", "integer"],
            ),
            (
                ConfigError::ValueType {
                    key: TypedKey::Table(MergedTable::Keybindings),
                    owner: None,
                    found: ValueType::Array,
                },
                vec!["keybindings", "array"],
            ),
            (
                env_var(EnvVarFault::UnsupportedType {
                    found: ValueType::Boolean,
                }),
                vec!["feature", "API_TOKEN", "boolean"],
            ),
            (
                env_var(EnvVarFault::UnknownFields {
                    fields: strings(&["cwd", "timeout"]),
                }),
                vec!["feature", "API_TOKEN", "cwd", "timeout"],
            ),
            (
                env_var(EnvVarFault::InvalidKey),
                vec!["feature", "API_TOKEN", "variable name"],
            ),
            (
                env_var(EnvVarFault::ManagedName),
                vec!["feature", "API_TOKEN", "WINTER_"],
            ),
            (
                env_var(EnvVarFault::MissingCommand),
                vec!["feature", "API_TOKEN", "command"],
            ),
            (
                env_var(EnvVarFault::InvalidFormat {
                    value: value("\"yaml\"", ValueType::String),
                }),
                vec!["feature", "API_TOKEN", "format", "\"yaml\"", "string"],
            ),
            (
                env_var(EnvVarFault::ShellNotBoolean {
                    found: ValueType::Integer,
                }),
                vec!["feature", "API_TOKEN", "shell", "integer"],
            ),
            (
                env_var(EnvVarFault::ExportsNotStringList),
                vec!["feature", "API_TOKEN", "exports"],
            ),
            (
                model_tier(ModelTierFault::NotVendorTable {
                    found: ValueType::String,
                }),
                vec!["quick", "string"],
            ),
            (
                model_tier(ModelTierFault::UnknownVendor {
                    vendor: "lantern".to_owned(),
                }),
                vec!["quick", "lantern"],
            ),
            (
                model_tier(ModelTierFault::ModelIdNotString {
                    vendor: "codex".to_owned(),
                    found: ValueType::Float,
                }),
                vec!["quick", "codex", "float"],
            ),
            (
                model_tier(ModelTierFault::ModelIdNotString {
                    vendor: "claude".to_owned(),
                    found: ValueType::String,
                }),
                vec!["quick", "claude", "non-empty string", "type string"],
            ),
            (
                model_tier(ModelTierFault::NoVendor),
                vec!["quick", "vendor"],
            ),
            (
                ConfigError::AgentOverridesNotTable {
                    file: ConfigFileName::Local,
                    found: ValueType::Array,
                },
                vec![
                    "agent_model_overrides",
                    ".winter/config.local.toml",
                    "array",
                ],
            ),
            (
                agent_override(AgentOverrideFault::UnknownTier {
                    label: "huge".to_owned(),
                    known: strings(&["quick", "deep"]),
                }),
                vec!["reviewer", "huge", "quick", "deep"],
            ),
            (
                agent_override(AgentOverrideFault::EmptyValue),
                vec!["reviewer", "empty"],
            ),
            (
                agent_override(AgentOverrideFault::WrongType {
                    found: ValueType::Integer,
                }),
                vec!["reviewer", "integer"],
            ),
            (
                agent_override(AgentOverrideFault::UnknownVendor {
                    vendor: "lantern".to_owned(),
                }),
                vec!["reviewer", "lantern"],
            ),
            (
                agent_override(AgentOverrideFault::NoVendor),
                vec!["reviewer", "vendor"],
            ),
            (
                agent_override(AgentOverrideFault::VendorModelId {
                    vendor: "claude".to_owned(),
                }),
                vec!["reviewer", "claude"],
            ),
            (
                agent_override(AgentOverrideFault::VendorValueType {
                    vendor: "codex".to_owned(),
                    found: ValueType::Boolean,
                }),
                vec!["reviewer", "codex", "boolean"],
            ),
            (
                agent_override(AgentOverrideFault::UnknownProfileKeys {
                    vendor: "opencode".to_owned(),
                    keys: strings(&["speed", "depth"]),
                }),
                vec!["reviewer", "opencode", "speed", "depth"],
            ),
            (
                agent_override(AgentOverrideFault::ProfileModel {
                    vendor: "claude".to_owned(),
                }),
                vec!["reviewer", "claude", "model"],
            ),
            (
                agent_override(AgentOverrideFault::ProfileEffort {
                    vendor: "codex".to_owned(),
                }),
                vec!["reviewer", "codex", "effort"],
            ),
            (
                agent_override(AgentOverrideFault::ProfileEmpty {
                    vendor: "opencode".to_owned(),
                }),
                vec!["reviewer", "opencode"],
            ),
        ]
    }

    #[test]
    fn a_keyed_config_error_names_each_value_it_carries_and_ends_with_exit_code_1() {
        let mut variants = Vec::new();
        for (error, carried) in keyed_config_errors() {
            let name = format!("{error:?}");
            let message = error.to_string();
            let variant = variant_of(&error);
            if !variants.contains(&variant) {
                variants.push(variant);
            }

            for text in carried {
                assert!(message.contains(text), "{name}: {text:?} in {message:?}");
            }
            assert_eq!(message.lines().count(), 1, "{name}: {message:?}");
            assert_eq!(
                Termination::Config(Box::new(error)).exit_code(),
                1,
                "{name}"
            );
        }

        assert_eq!(
            variants,
            [
                "FileWrite",
                "RemovedKey",
                "InvalidChoice",
                "DuplicateStandaloneName",
                "PrefixCollision",
                "RepositoriesNotArray",
                "Repository",
                "ValueType",
                "EnvVar",
                "ModelTier",
                "AgentOverridesNotTable",
                "AgentOverride"
            ]
        );
    }

    #[test]
    fn an_env_var_message_is_the_path_of_the_entry_and_its_fault_and_holds_nothing_else() {
        let cases = [
            (
                EnvVarFault::UnsupportedType {
                    found: ValueType::Array,
                },
                "env.feature.vars.API_TOKEN: a value of type array is not supported",
            ),
            (
                EnvVarFault::UnknownFields {
                    fields: strings(&["cwd", "timeout"]),
                },
                "env.feature.vars.API_TOKEN: unknown fields in the command entry: cwd, timeout",
            ),
            (
                EnvVarFault::InvalidKey,
                "env.feature.vars.API_TOKEN: the key must be a variable name, matching ^[A-Za-z_][A-Za-z0-9_]*$",
            ),
            (
                EnvVarFault::ManagedName,
                "env.feature.vars.API_TOKEN: a command entry cannot be declared under a WINTER_ key",
            ),
            (
                EnvVarFault::MissingCommand,
                "env.feature.vars.API_TOKEN: a command entry needs a non-empty command",
            ),
            (
                EnvVarFault::InvalidFormat {
                    value: value("\"yaml\"", ValueType::String),
                },
                "env.feature.vars.API_TOKEN: format must be raw, dotenv, or json, not the string \"yaml\"",
            ),
            (
                EnvVarFault::ShellNotBoolean {
                    found: ValueType::Integer,
                },
                "env.feature.vars.API_TOKEN: shell must be a boolean, found a value of type integer",
            ),
            (
                EnvVarFault::ExportsNotStringList,
                "env.feature.vars.API_TOKEN: exports must be an array of strings",
            ),
        ];

        for (fault, expected) in cases {
            assert_eq!(env_var(fault).to_string(), expected);
        }
    }

    #[test]
    fn a_key_of_a_repository_fault_renders_as_its_name_in_the_file() {
        assert_eq!(PathField::Path.to_string(), "path");
        assert_eq!(PathField::ConfigDir.to_string(), "config_dir");
        assert_eq!(NestedOnlyKey::Envs.to_string(), "envs");
        assert_eq!(NestedOnlyKey::InheritLocal.to_string(), "inherit_local");
        assert_eq!(NestedExcludedKey::Load.to_string(), "load");
        assert_eq!(NestedExcludedKey::Entry.to_string(), "entry");
    }

    #[test]
    fn a_typed_key_and_a_merged_table_render_as_their_name_in_the_file() {
        let typed_keys = [
            (TypedKey::GitExcludes, "git_excludes"),
            (TypedKey::Cmd, "cmd"),
            (TypedKey::MainBranch, "main_branch"),
            (TypedKey::Ref, "ref"),
            (TypedKey::Name, "name"),
            (TypedKey::Url, "url"),
            (TypedKey::Prefix, "prefix"),
            (TypedKey::Path, "path"),
            (TypedKey::ConfigDir, "config_dir"),
            (TypedKey::GitUser, "git.user"),
            (TypedKey::GitUserName, "git.user.name"),
            (TypedKey::GitUserEmail, "git.user.email"),
        ];
        let merged_tables = [
            (MergedTable::Git, "git"),
            (MergedTable::Keybindings, "keybindings"),
            (MergedTable::Tui, "tui"),
            (MergedTable::Env, "env"),
            (MergedTable::ModelTiers, "model_tiers"),
            (MergedTable::AgentModelOverrides, "agent_model_overrides"),
        ];

        for (key, name) in typed_keys {
            assert_eq!(key.to_string(), name, "{key:?}");
        }
        for (table, name) in merged_tables {
            assert_eq!(table.to_string(), name, "{table:?}");
            assert_eq!(TypedKey::Table(table).to_string(), name, "{table:?}");
        }
    }

    #[test]
    fn no_removed_provider_key_names_capabilities_as_its_replacement() {
        for removed in [
            RemovedKey::ServiceOrchestrator,
            RemovedKey::Capabilities,
            RemovedKey::Service,
        ] {
            let message = removed.to_string();
            let (_, replacement) = message.split_once(": ").expect("a replacement");

            assert!(!replacement.contains("capabilities"), "{message}");
        }
    }

    #[test]
    fn the_removed_env_vars_message_lists_the_keys_found_and_is_whole_without_any() {
        let with_keys = RemovedKey::EnvVars {
            keys: strings(&["API_TOKEN", "REGION"]),
        };
        let without_keys = RemovedKey::EnvVars { keys: Vec::new() };

        assert_eq!(
            ConfigError::RemovedKey(with_keys).to_string(),
            "[env.vars] is no longer read: use [env.feature.vars] or [env.workspace.vars] instead; \
             it holds API_TOKEN, REGION"
        );
        assert_eq!(
            ConfigError::RemovedKey(without_keys).to_string(),
            "[env.vars] is no longer read: use [env.feature.vars] or [env.workspace.vars] instead"
        );
    }

    #[test]
    fn the_message_of_a_model_id_is_true_of_an_empty_string_and_of_another_type() {
        let empty = model_tier(ModelTierFault::ModelIdNotString {
            vendor: "claude".to_owned(),
            found: ValueType::String,
        });
        let another_type = model_tier(ModelTierFault::ModelIdNotString {
            vendor: "codex".to_owned(),
            found: ValueType::Float,
        });

        assert_eq!(
            empty.to_string(),
            "model_tiers.quick: the model id of claude must be a non-empty string, \
             found a value of type string"
        );
        assert_eq!(
            another_type.to_string(),
            "model_tiers.quick: the model id of codex must be a non-empty string, \
             found a value of type float"
        );
    }

    #[test]
    fn a_value_type_error_names_the_type_its_key_accepts_and_the_repository_that_holds_the_key() {
        let of_the_document = ConfigError::ValueType {
            key: TypedKey::GitExcludes,
            owner: None,
            found: ValueType::String,
        };
        let of_a_repository = ConfigError::ValueType {
            key: TypedKey::Ref,
            owner: Some(RepoRef {
                kind: RepoKind::Standalone,
                label: "tools".to_owned(),
            }),
            found: ValueType::Integer,
        };
        let of_a_table = ConfigError::ValueType {
            key: TypedKey::GitUser,
            owner: None,
            found: ValueType::Array,
        };

        assert_eq!(
            of_the_document.to_string(),
            "git_excludes must be an array of strings, found a value of type string"
        );
        assert_eq!(
            of_a_repository.to_string(),
            "ref of the standalone repository tools must be a string, found a value of type integer"
        );
        assert_eq!(
            of_a_table.to_string(),
            "git.user must be a table, found a value of type array"
        );
    }

    #[test]
    fn the_root_not_found_message_names_the_start_directory_and_the_file_looked_for() {
        let message = root_not_found().to_string();

        assert!(message.contains("/somewhere/below"), "{message}");
        assert!(message.contains(".winter/config.toml"), "{message}");
    }

    #[test]
    fn file_read_names_the_path_and_the_cause() {
        let cause = FileCause::from(std::io::Error::other("permission denied"));
        let error = ConfigError::FileRead {
            path: PathBuf::from("/ws/.winter/config.toml"),
            cause,
        };

        let text = error.to_string();
        assert!(text.contains("/ws/.winter/config.toml"), "{text}");
        assert!(text.contains("permission denied"), "{text}");
    }

    #[test]
    fn unexpected_displays_its_source_and_exposes_it() {
        let error = InternalError::Unexpected {
            source: Box::new(std::io::Error::other("disk on fire")),
            backtrace: Backtrace::disabled(),
        };

        assert_eq!(error.to_string(), "disk on fire");
        assert!(error.source().is_some());
    }

    #[test]
    fn panic_displays_its_message_and_has_no_source() {
        let error = panic();

        assert_eq!(error.to_string(), "index out of range");
        assert!(error.source().is_none());
    }

    #[test]
    fn manifest_repo_message_preserves_rendering_and_equality() {
        let error = ManifestError::Load {
            value: ConfigValue {
                text: "\"never\"".into(),
                found: ValueType::String,
            },
        };
        let message = RepoMessage::Manifest(error.clone());

        assert_eq!(message.to_string(), error.to_string());
        assert_eq!(message, RepoMessage::Manifest(error));
    }

    #[test]
    fn only_an_excludes_declaration_matches_the_excludes_kind() {
        let excludes = RepoMessage::Manifest(ManifestError::ExcludesDeclaration(
            crate::extensions::ExcludesFault::NotTable {
                found: ValueType::String,
            },
        ));
        let load = RepoMessage::Manifest(ManifestError::Load {
            value: ConfigValue {
                text: "1".into(),
                found: ValueType::Integer,
            },
        });
        assert!(matches!(
            excludes,
            RepoMessage::Manifest(ManifestError::ExcludesDeclaration(_))
        ));
        assert!(!matches!(
            load,
            RepoMessage::Manifest(ManifestError::ExcludesDeclaration(_))
        ));
    }

    #[test]
    fn each_new_repo_message_renders_the_specs_wording() {
        let path = PathBuf::from("/ws/x");
        let cases = [
            (
                RepoMessage::UnresolvableRef {
                    r#ref: "v1".into(),
                    path: path.clone(),
                },
                "unresolvable ref 'v1' at /ws/x: not a branch, tag, or commit SHA",
            ),
            (
                RepoMessage::DirtyRePin { name: "a".into() },
                "refusing to re-pin 'a': working tree has uncommitted changes; commit or stash first (or run `winter-workspace fetch --standalone` to sync refs)",
            ),
            (
                RepoMessage::NotPinned {
                    name: "it's".into(),
                },
                "standalone repo \"it's\" has no `ref` configured — nothing to update",
            ),
            (
                RepoMessage::NoPinnedNamed { name: "a".into() },
                "no pinned standalone repo named 'a'",
            ),
            (
                RepoMessage::NoStandaloneNamed { name: "a".into() },
                "no standalone repo named 'a'",
            ),
            (
                RepoMessage::MissingCheckout {
                    name: "it's".into(),
                    path,
                },
                "cannot fingerprint it's: /ws/x does not exist",
            ),
        ];
        for (message, text) in cases {
            assert_eq!(message.to_string(), text);
        }
    }

    #[test]
    fn each_bootstrap_repo_message_renders_its_wording() {
        let path = PathBuf::from("/ws/x");
        let unsafe_location = |reason| RepoMessage::UnsafeLocation {
            name: "a".into(),
            path: path.clone(),
            reason,
        };
        let mismatch = |found| RepoMessage::OriginMismatch {
            name: "a".into(),
            path: path.clone(),
            declared: "git@h:a.git".into(),
            found,
        };
        let cases = [
            (
                RepoMessage::NoUrl { name: "a".into() },
                "no `url` declared in config; cannot clone",
            ),
            (
                RepoMessage::NotARepository {
                    name: "a".into(),
                    path: path.clone(),
                },
                "cannot reconcile a: /ws/x is not the top of a git work tree",
            ),
            (
                mismatch(Some("git@h:b.git".into())),
                "cannot reconcile a: /ws/x was declared with url git@h:a.git, but its remote.origin.url is git@h:b.git",
            ),
            (
                mismatch(None),
                "cannot reconcile a: /ws/x was declared with url git@h:a.git, but no remote.origin.url is set",
            ),
            (
                RepoMessage::CommandFailed {
                    name: "a".into(),
                    command: "make setup".into(),
                    returncode: 2,
                },
                "`make setup` exited with code 2",
            ),
            (
                RepoMessage::CommandNotStarted {
                    name: "a".into(),
                    command: "make setup".into(),
                    cause: "no such file".into(),
                },
                "`make setup` — no such file",
            ),
            (
                RepoMessage::NoExcludeFile {
                    name: "a".into(),
                    path: path.clone(),
                },
                "could not locate .git/info/exclude at /ws/x",
            ),
            (
                unsafe_location(UnsafeReason::OutsideWorkspace),
                "refusing to clone a into /ws/x: outside the workspace",
            ),
            (
                unsafe_location(UnsafeReason::ReservedDirectory),
                "refusing to clone a into /ws/x: reserved directory",
            ),
            (
                unsafe_location(UnsafeReason::Overlaps { name: "b".into() }),
                "refusing to clone a into /ws/x: overlaps b",
            ),
        ];
        for (message, text) in cases {
            assert_eq!(message.to_string(), text);
        }
    }

    #[test]
    fn each_nested_refusal_renders_the_specs_wording() {
        let root = PathBuf::from("/ws/alpha/child");
        let cases = [
            (
                RepoMessage::OwnRootOnChain {
                    own: "/ws".into(),
                    root: root.clone(),
                },
                "this winter-workspace resolved workspace /ws, which an enclosing nested call already runs in; refusing to run the nested workspace at /ws/alpha/child from it",
            ),
            (
                RepoMessage::RootOnChain { root: root.clone() },
                "nested workspace at /ws/alpha/child is already being run by an enclosing winter-workspace call; refusing to re-enter it",
            ),
            (
                RepoMessage::NoNestedConfig { root: root.clone() },
                "nested workspace at /ws/alpha/child has no .winter/config.toml; refusing to run winter-workspace there",
            ),
            (
                RepoMessage::NestedRootMismatch {
                    root: root.clone(),
                    reported: Some("/ws".into()),
                },
                "winter-workspace in /ws/alpha/child resolved workspace /ws, not the nested workspace; refusing to run it",
            ),
            (
                RepoMessage::NestedRootMismatch {
                    root: root.clone(),
                    reported: None,
                },
                "winter-workspace in /ws/alpha/child resolved no workspace, not the nested workspace; refusing to run it",
            ),
            (
                RepoMessage::NestedNotStarted {
                    command: "winter-workspace setup".into(),
                    root,
                    cause: "no such file".into(),
                },
                "`winter-workspace setup` could not start in /ws/alpha/child",
            ),
            (
                RepoMessage::NestedCommandFailed {
                    command: "winter-workspace setup".into(),
                    returncode: 2,
                },
                "nested `winter-workspace setup` exited with code 2",
            ),
        ];
        for (message, text) in cases {
            assert_eq!(message.to_string(), text);
        }
    }

    #[test]
    fn each_nested_read_failure_names_where_and_what() {
        let root = PathBuf::from("/ws/alpha/child");
        let cases = [
            (
                RepoMessage::NestedStatusFailed { root: root.clone() },
                "`winter-workspace status --json` failed in the nested workspace at /ws/alpha/child",
            ),
            (
                RepoMessage::NestedStatusNotJson {
                    root: root.clone(),
                    cause: "expected value at line 1".into(),
                },
                "`winter-workspace status --json` in the nested workspace at /ws/alpha/child did not write JSON: expected value at line 1",
            ),
            (
                RepoMessage::NestedStatusShape {
                    root: root.clone(),
                    detail: "projects is {}; expected array".into(),
                },
                "`winter-workspace status --json` in the nested workspace at /ws/alpha/child wrote an unexpected document: projects is {}; expected array",
            ),
            (
                RepoMessage::NestedConfigUnreadable {
                    path: root.join(".winter/config.toml"),
                    cause: "expected `=`".into(),
                },
                "nested workspace config /ws/alpha/child/.winter/config.toml cannot be loaded: expected `=`",
            ),
        ];
        for (message, text) in cases {
            assert_eq!(message.to_string(), text);
        }
    }

    #[test]
    fn a_refused_delegation_names_the_ports_and_the_remedies() {
        let refused = |envs_fit| RepoMessage::DelegationRefused {
            repo: "child".into(),
            env: "alpha".into(),
            used: 100,
            available: 60,
            per_env: 20,
            outer_ports_per_env: 120,
            slices: 2,
            raise_to: 200,
            envs_fit,
        };
        let shared = "nested workspace 'child' needs 100 ports for env 'alpha' ((envs_per_workspace + 1) x ports_per_env of 20), but its slice of the outer env band holds only 60 (outer ports_per_env of 120 split into 2 equal slices, the first for the parent's own services). Raise the outer `ports_per_env` to at least 200";

        assert_eq!(
            refused(Some(1)).to_string(),
            format!("{shared}, or set `envs = 1` or fewer on its [[project_repository]] entry.")
        );
        assert_eq!(
            refused(None).to_string(),
            format!("{shared}, or lower the nested workspace's `ports_per_env`.")
        );
    }

    #[test]
    fn a_delegation_overflow_names_the_repository_the_environment_and_the_value() {
        let overflow = RepoMessage::DelegationOverflow {
            repo: "child".into(),
            env: "alpha".into(),
            cause: "nested slice base exceeds the integer range".into(),
        };

        assert_eq!(
            overflow.to_string(),
            "nested workspace 'child' cannot be delegated to for env 'alpha': nested slice base exceeds the integer range"
        );
    }

    #[test]
    fn each_bootstrap_git_operation_renders_its_name() {
        let cases = [
            (GitOperation::Clone, "clone"),
            (GitOperation::Config, "git config"),
            (GitOperation::ExcludeLocate, "exclude file lookup"),
            (GitOperation::Toplevel, "work tree top read"),
            (GitOperation::OriginUrl, "origin URL read"),
            (GitOperation::LocalOnly, "local-only commit probe"),
            (GitOperation::StashList, "stash list"),
        ];
        for (operation, text) in cases {
            assert_eq!(operation.to_string(), text);
        }
    }

    #[test]
    fn each_coordinated_git_operation_renders_its_name() {
        let cases = [
            (GitOperation::UpstreamProbe, "upstream probe"),
            (GitOperation::UnsetUpstream, "upstream removal"),
            (GitOperation::SourceSync, "source checkout sync"),
            (GitOperation::Integrate, "integration"),
            (GitOperation::Abort, "abort of a merge or rebase"),
            (GitOperation::Push, "push"),
            (GitOperation::TrackingRead, "tracking read"),
            (GitOperation::TrackingAheadProbe, "tracking-ahead probe"),
            (GitOperation::LocalFastForward, "local fast-forward"),
            (GitOperation::LocalWorkProbe, "local-work probe"),
            (
                GitOperation::TrackingAheadBehindProbe,
                "tracking ahead/behind probe",
            ),
            (GitOperation::Diff, "diff"),
            (GitOperation::BranchAheadProbe, "branch ahead probe"),
        ];
        for (operation, text) in cases {
            assert_eq!(operation.to_string(), text);
        }
    }

    #[test]
    fn a_ref_token_error_ends_as_a_command_failure() {
        let ending = Termination::Command(Box::new(CommandError::from(RefTokenError::Unknown {
            token: "mian".to_owned(),
            r#ref: "{mian}".to_owned(),
        })));

        assert_eq!(ending.error_type(), Some("Command"));
        assert_eq!(ending.exit_code(), 1);
    }

    #[test]
    fn each_dashboard_error_ends_as_a_command_failure_with_its_message() {
        let cases = [
            (DashboardError::NoTerminal, "the dashboard needs a terminal"),
            (
                DashboardError::Terminal(std::io::Error::other("the draw failed")),
                "terminal: the draw failed",
            ),
        ];
        for (error, message) in cases {
            let ending = Termination::Command(Box::new(CommandError::from(error)));

            assert_eq!(ending.error_type(), Some("Command"), "{message}");
            assert_eq!(ending.exit_code(), 1, "{message}");
            assert_eq!(ending.diagnostic(), Some(format!("error: {message}")));
        }
    }

    #[test]
    fn a_history_error_ends_as_a_command_failure() {
        let ending =
            Termination::Command(Box::new(CommandError::from(HistoryError::JsonNeedsForce)));

        assert_eq!(ending.error_type(), Some("Command"));
        assert_eq!(ending.exit_code(), 1);
        assert_eq!(
            ending.diagnostic().as_deref(),
            Some("error: `env clean --json` needs `--force` or `--dry-run`")
        );
    }

    #[test]
    fn each_history_repo_message_renders_the_specs_wording() {
        let path = PathBuf::from("/ws/alpha/api");
        let cases = [
            (
                RepoMessage::NotAGitWorktree { path: path.clone() },
                "/ws/alpha/api is not a git worktree",
            ),
            (
                RepoMessage::UnrecognisedClean {
                    path,
                    line: "Deleted notes.txt".into(),
                },
                "git clean output not recognised at /ws/alpha/api: Deleted notes.txt",
            ),
        ];
        for (message, text) in cases {
            assert_eq!(message.to_string(), text);
        }
    }

    #[test]
    fn each_history_git_operation_renders_its_name() {
        let cases = [
            (GitOperation::AbandonmentProbe, "abandonment probe"),
            (GitOperation::UntrackedProbe, "untracked probe"),
            (GitOperation::Reset, "reset"),
            (GitOperation::Clean, "clean"),
        ];
        for (operation, text) in cases {
            assert_eq!(operation.to_string(), text);
        }
    }

    #[test]
    fn a_chain_error_ends_as_a_command_failure_with_its_own_text() {
        let ending = Termination::Command(Box::new(CommandError::from(ChainError::EmptyBase)));

        assert_eq!(ending.error_type(), Some("Command"));
        assert_eq!(ending.exit_code(), 1);
        assert_eq!(
            ending.diagnostic().as_deref(),
            Some("error: Empty BASE is not allowed")
        );
    }

    #[test]
    fn a_repo_failure_of_a_rebase_names_the_operation_and_the_repository() {
        let error = RepoError {
            message: RepoMessage::GitFailure {
                operation: GitOperation::Rebase,
                repo: "api".to_owned(),
            },
            ..failed_status()
        };

        assert_eq!(GitOperation::Rebase.to_string(), "rebase");
        assert_eq!(error.to_string(), "rebase failed for api");
    }

    #[test]
    fn a_status_collection_failure_exits_2_with_the_text_of_its_cause() {
        let ending = Termination::StatusCollection(Box::new(status_collection()));

        assert_eq!(ending.exit_code(), 2);
        assert_eq!(ending.error_type(), Some("StatusCollection"));
        assert_eq!(ending.diagnostic().as_deref(), Some("error: disk on fire"));
        assert!(status_collection().source().is_some());
    }

    #[test]
    fn each_bootstrap_error_renders_its_wording() {
        let initialized = BootstrapError::AlreadyInitialized {
            path: PathBuf::from("/ws/.winter/config.toml"),
        };

        assert_eq!(
            initialized.to_string(),
            "/ws/.winter/config.toml already exists; run `winter-workspace setup` to reconcile it"
        );
        assert_eq!(
            BootstrapError::JsonNeedsForce.to_string(),
            "`prune --json` needs `--force` or `--dry-run`"
        );
    }

    #[test]
    fn a_bootstrap_error_ends_as_a_command_failure() {
        let ending = Termination::Command(Box::new(CommandError::Bootstrap(
            BootstrapError::JsonNeedsForce,
        )));

        assert_eq!(ending.error_type(), Some("Command"));
        assert_eq!(ending.exit_code(), 1);
    }

    #[test]
    fn floats_render_as_repr_renders_them() {
        for (number, text) in [
            (1.0, "1.0"),
            (1e20, "1e+20"),
            (1e-5, "1e-05"),
            (-2.5e-7, "-2.5e-07"),
            (f64::INFINITY, "inf"),
        ] {
            assert_eq!(float_repr(number), text);
        }
    }

    #[test]
    fn repr_quotes_a_string_literal() {
        assert_eq!(repr("a"), "'a'");
        assert_eq!(repr("it's"), "\"it's\"");
        assert_eq!(repr("it's \"x\""), "'it\\'s \"x\"'");
        assert_eq!(repr("a\\b\tc\n\u{1}\u{7f}"), "'a\\\\b\\tc\\n\\x01\\x7f'");
        assert_eq!(repr("é\u{200b}\u{1f600}"), "'é\\u200b😀'");
    }

    #[test]
    fn a_selection_error_renders_its_wording() {
        assert_eq!(
            SelectionError::EmptyPattern.to_string(),
            "empty pattern is not allowed"
        );
        assert_eq!(
            SelectionError::NotBareName {
                pattern: "a/b".into()
            }
            .to_string(),
            "invalid pattern 'a/b': this command takes bare names, not '<segment>/<segment>' (no '/')"
        );
        assert_eq!(
            SelectionError::NotEnvRepo {
                pattern: "a/b/c".into()
            }
            .to_string(),
            "invalid pattern 'a/b/c': expected <env>/<repo> (one '/' max)"
        );
    }

    #[test]
    fn each_env_name_error_names_the_name_and_its_fault() {
        let name = || "a-name".to_owned();
        let not_a_branch = |fault| EnvNameError::NotABranchName {
            name: name(),
            fault,
        };
        let reserved = |location| EnvNameError::Reserved {
            name: name(),
            location,
        };
        let branch = "environment name \"a-name\" is not a valid branch name:";
        let taken = "environment name \"a-name\" is reserved:";
        let cases = [
            (EnvNameError::Empty, "environment name is empty".to_owned()),
            (
                EnvNameError::NotOneComponent { name: name() },
                "environment name \"a-name\" holds a '/': an environment is one directory under the workspace root"
                    .to_owned(),
            ),
            (
                EnvNameError::LeadingDot { name: name() },
                "environment name \"a-name\" starts with '.'".to_owned(),
            ),
            (
                not_a_branch(BranchFault::DoubleDot),
                format!("{branch} it holds '..'"),
            ),
            (
                not_a_branch(BranchFault::Forbidden { c: '\u{7f}' }),
                format!("{branch} it holds the forbidden character '\\u{{7f}}'"),
            ),
            (
                not_a_branch(BranchFault::AtBrace),
                format!("{branch} it holds '@{{'"),
            ),
            (
                not_a_branch(BranchFault::LoneAt),
                format!("{branch} it is '@'"),
            ),
            (
                not_a_branch(BranchFault::TrailingDot),
                format!("{branch} it ends with '.'"),
            ),
            (
                not_a_branch(BranchFault::LockSuffix),
                format!("{branch} it ends with '.lock'"),
            ),
            (
                not_a_branch(BranchFault::LeadingDash),
                format!("{branch} it starts with '-'"),
            ),
            (
                not_a_branch(BranchFault::Head),
                format!("{branch} it is 'HEAD'"),
            ),
            (
                reserved(ReservedLocation::Workspace),
                format!("{taken} 'workspace' names the workspace service scope"),
            ),
            (
                reserved(ReservedLocation::Projects),
                format!("{taken} 'projects' holds the source checkouts"),
            ),
            (
                reserved(ReservedLocation::Standalone {
                    name: "docs".into(),
                    path: "ext/docs".into(),
                }),
                format!("{taken} the standalone repository docs is at ext/docs"),
            ),
        ];
        for (error, text) in cases {
            assert_eq!(error.to_string(), text);
        }
    }

    #[test]
    fn an_unknown_env_names_the_env_and_the_path_it_carries() {
        let error = SelectionError::UnknownEnv {
            env: "beta".into(),
            path: PathBuf::from("/ws/beta"),
        };

        assert_eq!(
            error.to_string(),
            "no environment named 'beta': none is registered and /ws/beta is not a directory"
        );
    }

    #[test]
    fn an_env_name_refusal_and_an_unknown_env_end_as_command_failures() {
        for error in [
            CommandError::EnvName(EnvNameError::Empty),
            CommandError::Selection(SelectionError::UnknownEnv {
                env: "beta".into(),
                path: PathBuf::from("/ws/beta"),
            }),
        ] {
            let text = format!("error: {error}");
            let ending = Termination::Command(Box::new(error));

            assert_eq!(ending.exit_code(), 1);
            assert_eq!(ending.error_type(), Some("Command"));
            assert_eq!(ending.diagnostic(), Some(text));
        }
    }

    #[test]
    fn each_env_lifecycle_repo_message_renders_its_wording() {
        let path = || PathBuf::from("/ws/alpha/api");
        let cases = [
            (
                RepoMessage::SourceCheckoutMissing {
                    name: "api".into(),
                    path: PathBuf::from("/ws/projects/api"),
                },
                "source checkout missing at /ws/projects/api. Run `winter-workspace setup` first.",
            ),
            (
                RepoMessage::NotAWorktreeOf {
                    name: "api".into(),
                    path: path(),
                },
                "/ws/alpha/api is not a worktree of the source checkout of api",
            ),
            (
                RepoMessage::HeadDetached {
                    name: "api".into(),
                    path: path(),
                    upstream: "origin/master".into(),
                },
                "set-upstream-to origin/master failed at /ws/alpha/api: HEAD is detached",
            ),
            (
                RepoMessage::BadUpstream {
                    name: "api".into(),
                    upstream: "origin".into(),
                },
                "expected '<remote>/<branch>', got origin",
            ),
            (
                RepoMessage::EnvDirectoryMissing {
                    name: "alpha".into(),
                    path: PathBuf::from("/ws/alpha"),
                },
                "env directory not found at /ws/alpha",
            ),
            (
                RepoMessage::Dirty {
                    env: "alpha".into(),
                    entries: vec!["api".into(), "web".into()],
                },
                "refusing to destroy — dirty worktrees: api, web. Re-run with --force to bypass.",
            ),
            (
                RepoMessage::InventoryUnreadable {
                    env: "alpha".into(),
                    path: PathBuf::from("/ws/alpha"),
                    cause: "permission denied".into(),
                },
                "cannot list the env directory /ws/alpha: permission denied",
            ),
            (
                RepoMessage::WorktreesKept {
                    env: "alpha".into(),
                    path: PathBuf::from("/ws/alpha"),
                    failed: vec!["api".into(), "web".into()],
                },
                "keeping /ws/alpha and its index: api, web could not be removed",
            ),
            (
                RepoMessage::NestedUnreadable {
                    env: "alpha".into(),
                    repos: vec!["api".into(), "web".into()],
                },
                "refusing to destroy — cannot read nested workspace: api, web; keeping the env.",
            ),
            (
                RepoMessage::NestedUnpushed {
                    env: "alpha".into(),
                    entries: vec!["api (nested: a)".into(), "web (nested: b)".into()],
                },
                "refusing to destroy — unpushed work in nested workspaces: api (nested: a), web (nested: b). \
                 It would be deleted with the worktree; to keep it, commit and push it or move it out of the \
                 worktree first, or re-run with --force to delete it.",
            ),
            (
                RepoMessage::NestedEnvNotDestroyed {
                    env: "alpha".into(),
                },
                "aborting destroy — a nested env could not be destroyed; keeping the env.",
            ),
            (
                RepoMessage::NestedServicesNotStopped {
                    env: "alpha".into(),
                },
                "aborting destroy — a nested workspace's services could not be stopped; keeping the env.",
            ),
            (
                RepoMessage::StrictAbort {
                    env: "alpha".into(),
                    phase: StrictPhase::ProvisionTeardown,
                },
                "aborting destroy — provision teardown failed and --strict was set",
            ),
            (
                RepoMessage::ProvisionTeardown {
                    env: "alpha".into(),
                    stage: "data".into(),
                    cause: ProvisionCause::Config("bad".into()),
                },
                "provision teardown of data: config error: bad",
            ),
            (
                RepoMessage::ProvisionTeardown {
                    env: "alpha".into(),
                    stage: "data".into(),
                    cause: ProvisionCause::Status {
                        status: "error".into(),
                        stop: None,
                    },
                },
                "provision teardown of data: failed with status 'error'",
            ),
            (
                RepoMessage::ProvisionTeardown {
                    env: "alpha".into(),
                    stage: "resource".into(),
                    cause: ProvisionCause::Status {
                        status: "aborted".into(),
                        stop: Some("interrupted: x".into()),
                    },
                },
                "provision teardown of resource: failed with status 'aborted': interrupted: x",
            ),
        ];
        for (message, text) in cases {
            assert_eq!(message.to_string(), text);
        }
    }

    #[test]
    fn each_env_lifecycle_git_operation_renders_its_name() {
        let cases = [
            (GitOperation::BranchExists, "local branch probe"),
            (GitOperation::WorktreeAdd, "worktree add"),
            (GitOperation::WorktreeList, "worktree list"),
            (GitOperation::CommonDir, "common git directory read"),
            (GitOperation::Tracking, "tracking read"),
            (GitOperation::SetUpstream, "upstream write"),
            (GitOperation::WorktreeRemove, "worktree removal"),
        ];
        for (operation, text) in cases {
            assert_eq!(operation.to_string(), text);
        }
    }

    #[test]
    fn a_usage_rule_renders_the_three_part_diagnostic() {
        let error = UsageError::Rule {
            command_path: vec!["provision".into(), "clean".into()],
            usage: Usage {
                line: "Usage: winter-workspace provision clean <PATTERNS>...".into(),
                help_command: "winter-workspace provision clean --help".into(),
            },
            rule: UsageRule::UnconfirmedCleanup,
        };
        assert_eq!(
            error.to_string(),
            format!(
                "{ERROR_MARKER}provision clean needs --confirm-clean or --dry-run\n\
                     Usage: winter-workspace provision clean <PATTERNS>...\n\
                     For help, run 'winter-workspace provision clean --help'."
            )
        );
    }

    #[test]
    fn a_lock_error_renders_through_config_error() {
        let error = ConfigError::Lock(LockError::UnsupportedVersion {
            path: PathBuf::from("/ws/.winter/config.lock"),
            found: None,
        });
        assert_eq!(
            error.to_string(),
            "/ws/.winter/config.lock: unsupported lock file version"
        );
    }

    #[test]
    fn each_provision_command_error_renders_its_wording() {
        let selector = || "feature.db".to_owned();
        let cases = [
            (
                ProvisionCommandError::ResetWithDestroy,
                "--reset and --destroy are mutually exclusive",
            ),
            (
                ProvisionCommandError::SeedWithoutResourceStage,
                "--seed requires --stage resource",
            ),
            (
                ProvisionCommandError::SeedWithAction { flag: "--reset" },
                "--seed cannot be used with --reset",
            ),
            (
                ProvisionCommandError::SeedWithAction { flag: "--destroy" },
                "--seed cannot be used with --destroy",
            ),
            (
                ProvisionCommandError::SeedWithName,
                "--seed cannot be used with --name",
            ),
            (
                ProvisionCommandError::ActionWithoutTarget { flag: "--destroy" },
                "--destroy requires --stage or --name",
            ),
            (
                ProvisionCommandError::SelectorShape {
                    selector: "db".to_owned(),
                },
                "invalid --name 'db': expected <scope>.<name> with both parts non-empty",
            ),
            (
                ProvisionCommandError::SelectorScope {
                    selector: "env.db".to_owned(),
                    token: "env".to_owned(),
                },
                "invalid --name 'env.db': unknown scope 'env'; expected workspace, feature, or worktree",
            ),
            (
                ProvisionCommandError::SelectorUnmatched {
                    selector: selector(),
                    scope: HandlerScope::Environment,
                    name: "db".to_owned(),
                },
                "--name 'feature.db' matches nothing: no feature-environment handler is named 'db'",
            ),
            (
                ProvisionCommandError::SelectorStage {
                    selector: selector(),
                    resolved: Stage::Resource,
                    given: Stage::Data,
                },
                "--name 'feature.db' selects a handler of the resource stage, not of --stage data",
            ),
            (
                ProvisionCommandError::EnvMissing {
                    env: "alpha".to_owned(),
                    path: PathBuf::from("/ws/alpha"),
                },
                "environment alpha does not exist (expected /ws/alpha); run `winter-workspace env create alpha`",
            ),
        ];
        for (error, text) in cases {
            assert_eq!(error.to_string(), text);
        }
    }

    #[test]
    fn a_service_token_error_names_the_label_the_name_the_token_and_the_fault() {
        let faults = [
            (
                TokenFault::Shape,
                "it must be <scope>/<service> with both parts non-empty",
            ),
            (
                TokenFault::OtherEnv {
                    env: "beta".to_owned(),
                },
                "it names the environment 'beta', which is not the one being provisioned",
            ),
            (
                TokenFault::EnvInWorkspacePhase {
                    env: "beta".to_owned(),
                },
                "it names the environment 'beta', and a workspace-scope handler can require workspace services only",
            ),
        ];
        for (fault, reason) in faults {
            for (name, handler) in [
                (None, "handler project/data[workspace]"),
                (
                    Some("seed".to_owned()),
                    "handler project/data[workspace] named 'seed'",
                ),
            ] {
                let error = ProvisionCommandError::ServiceToken {
                    label: "project/data[workspace]".to_owned(),
                    name,
                    token: "beta/db".to_owned(),
                    fault: fault.clone(),
                };

                assert_eq!(
                    error.to_string(),
                    format!("{handler}: required service 'beta/db': {reason}")
                );
            }
        }
    }

    #[test]
    fn each_provision_entry_error_names_the_sub_target_the_index_and_what_is_wrong() {
        let key = || "data".to_owned();
        let command = |field, fault| ProvisionEntryError::Command {
            key: key(),
            index: 0,
            field,
            fault,
        };
        let cases = [
            (
                ProvisionEntryError::UnknownSubtarget {
                    key: "seeds".to_owned(),
                },
                "[provision] has an unknown sub-target 'seeds': the sub-targets are dependency, resource, and data",
            ),
            (
                ProvisionEntryError::NotTableList {
                    key: key(),
                    found: ValueType::String,
                },
                "provision.data must be an array of tables, found a value of type string",
            ),
            (
                ProvisionEntryError::NotTable {
                    key: key(),
                    index: 0,
                    found: ValueType::Integer,
                },
                "provision.data[0] must be a table, found a value of type integer",
            ),
            (
                ProvisionEntryError::UnknownKeys {
                    key: key(),
                    index: 1,
                    keys: strings(&["when", "retry"]),
                },
                "provision.data[1]: unknown keys: when, retry",
            ),
            (
                ProvisionEntryError::MissingScope {
                    key: key(),
                    index: 0,
                },
                "provision.data[0]: scope is required: workspace, feature-environment, or feature-worktree",
            ),
            (
                ProvisionEntryError::InvalidScope {
                    key: key(),
                    index: 0,
                    value: value("\"env\"", ValueType::String),
                },
                "provision.data[0]: scope must be workspace, feature-environment, or feature-worktree, not the string \"env\"",
            ),
            (
                command(CommandField::Apply, CommandFault::Missing),
                "provision.data[0]: apply is required",
            ),
            (
                command(CommandField::Destroy, CommandFault::EmptyString),
                "provision.data[0]: destroy is an empty string",
            ),
            (
                command(CommandField::Reset, CommandFault::EmptyList),
                "provision.data[0]: reset is an empty array",
            ),
            (
                command(
                    CommandField::Clean,
                    CommandFault::ItemNotString {
                        item: 0,
                        found: ValueType::Boolean,
                    },
                ),
                "provision.data[0]: clean item 0 must be a string, found a value of type boolean",
            ),
            (
                command(CommandField::Apply, CommandFault::EmptyItem { item: 2 }),
                "provision.data[0]: apply item 2 is an empty string",
            ),
            (
                command(
                    CommandField::Apply,
                    CommandFault::WrongType {
                        found: ValueType::Table,
                    },
                ),
                "provision.data[0]: apply must be a string or an array of strings, found a value of type table",
            ),
            (
                ProvisionEntryError::RequiredServicesNotAllowed {
                    key: "dependency".to_owned(),
                    index: 0,
                },
                "provision.dependency[0]: required_services is allowed only under resource and data",
            ),
            (
                ProvisionEntryError::RequiredServicesType {
                    key: key(),
                    index: 0,
                },
                "provision.data[0]: required_services must be an array of strings",
            ),
            (
                ProvisionEntryError::ProjectNotAllowed {
                    key: key(),
                    index: 0,
                    scope: "workspace".to_owned(),
                },
                "provision.data[0]: project is allowed only with scope feature-environment, not workspace",
            ),
            (
                ProvisionEntryError::ProjectType {
                    key: key(),
                    index: 0,
                },
                "provision.data[0]: project must be a non-empty string",
            ),
            (
                ProvisionEntryError::ProjectUnknown {
                    key: key(),
                    index: 0,
                    project: "docs".to_owned(),
                    declared: strings(&["api", "web"]),
                },
                "provision.data[0]: project 'docs' is not the name of a declared project repository; the declared names are: api, web",
            ),
            (
                ProvisionEntryError::ProjectUnknown {
                    key: key(),
                    index: 0,
                    project: "docs".to_owned(),
                    declared: Vec::new(),
                },
                "provision.data[0]: project 'docs' is not the name of a declared project repository; no project repository declares a name",
            ),
            (
                ProvisionEntryError::NameType {
                    key: key(),
                    index: 0,
                },
                "provision.data[0]: name must be a non-empty string",
            ),
            (
                ProvisionEntryError::NameDuplicate {
                    key: key(),
                    index: 3,
                    name: "seed".to_owned(),
                    scope: "workspace".to_owned(),
                },
                "provision.data[3]: name 'seed' is already used by another handler of scope workspace",
            ),
        ];
        for (error, text) in cases {
            assert_eq!(error.to_string(), text);
            assert_eq!(ConfigError::ProvisionEntry(error).to_string(), text);
        }
    }

    #[test]
    fn a_panics_text_is_its_message_whatever_the_payload_string_type() {
        assert_eq!(panic_text(&"static message"), "static message");
        assert_eq!(panic_text(&String::from("owned message")), "owned message");
        assert_eq!(panic_text(&42_u32), "a worker panicked");
    }

    #[test]
    fn the_provision_errors_end_with_exit_code_1() {
        let command = CommandError::from(ProvisionCommandError::SeedWithName);
        let text = format!("error: {command}");
        let ending = Termination::Command(Box::new(command));
        assert_eq!(ending.exit_code(), 1);
        assert_eq!(ending.diagnostic(), Some(text));

        let config = ConfigError::ProvisionEntry(ProvisionEntryError::NameType {
            key: "data".to_owned(),
            index: 0,
        });
        assert_eq!(Termination::Config(Box::new(config)).exit_code(), 1);
    }
}
