//! The library of the `winter-workspace` binary: parsing, commands, domain, and adapters.
//!
//! The library returns values. It writes results to the handles of the [`Invocation`] it is given and never
//! names a process stream, the process environment, or a process exit; the binary binds those and maps the
//! returned [`Termination`] to an exit code.

mod agent_cells;
mod agent_models;
mod agents_md;
mod arguments;
mod bootstrap;
mod bootstrap_command;
mod checks;
mod config_edit;
mod config_file;
mod config_load;
mod config_lock;
mod config_merge;
mod config_model;
mod confirm;
mod context;
mod dashboard;
mod diagnostics;
mod diff;
#[cfg(test)]
#[path = "../build/discover.rs"]
mod discover;
mod doctor;
mod drift;
mod env_create;
mod env_destroy;
mod env_index;
mod env_list;
mod env_name;
mod env_reset;
mod env_selection;
mod env_show;
mod environments;
mod extensions;
mod fan_out;
mod files;
mod fingerprint;
mod git;
mod graph;
mod groups;
mod harness;
mod history;
mod hooks;
mod index_lookup;
mod init_events;
mod integration;
mod lint;
mod load_select;
mod locations;
mod log_writer;
mod logging;
mod managed_block;
mod merge;
mod nested;
mod output;
mod parse;
mod pattern_match;
mod pins;
mod ports;
mod process;
mod programs;
mod provision;
mod provision_command;
mod prune;
mod push;
mod ref_tokens;
mod refresh;
mod registry;
mod repository_catalog;
mod restack;
mod scope_env;
mod scripts;
mod services;
mod space;
mod standalone_command;
mod state_registry;
mod status;
mod targets;
mod termination;
#[cfg(test)]
#[path = "../build/topics.rs"]
mod topic_sources;
mod topics;
mod trace;
mod tracking;
mod workspace_exclude;
mod workspace_files;
mod workspace_root;

pub use agent_models::canonical::{
    AgentsDirType, CanonicalAgent, KnownAgent, ParseError, SourceError, Tools, Uncaught,
    agents_root, candidate_files, known_agents, parse as parse_agent, read_agent,
};
pub use agent_models::matrix::{
    AgentEntry, Matrix, OverrideEntry, OverrideHarness, TierEntry, build as build_agent_matrix,
};
pub use agent_models::native::{AgentError, NativeAgent, PermissionLoss, native, project};
pub use agent_models::resolve::{
    AgentResolution, EffortLayer, EffortResolution, ModelResolution, OverrideModel,
    ResolutionError as AgentResolutionError, override_layer, resolve as resolve_agent_model,
};
pub use agent_models::tiers::{ModelLayer, SourcedValue, TierCell, TierTable};
pub use agent_models::yaml::{YamlError, YamlMapping, YamlType, YamlValue, read_yaml};
pub use agents_md::{Conflict, Placement, SAFETY_BLOCK, Shim, place, refresh, shim};
pub use arguments::SplitError;
pub use bootstrap::checkout::{
    Cause, Checkout, CheckoutError, Declared, Step, run as run_checkout,
};
pub use bootstrap::{
    Action, BootstrapError, InitError, InitEvent, InitSink, TextStream, reconcile, text,
};
pub use checks::{
    CheckStatus, LintCheckOutcome, LintFinding, LintScope, LintScopeKind, ProbeResult,
    run_extension_lint, run_extension_probes, run_workspace_lint, run_workspace_probe,
};
pub use config_edit::{
    CatalogError, RepositoryKind, StandaloneOption, sets_local_keys, upsert_local_keys,
};
pub use config_load::load as load_workspace;
pub use config_lock::{LockEntry, LockEntryFault, LockError, RefKind, read_lock, upsert_lock};
pub use config_model::{
    AdoptExtensions, AgentOverride, DashboardLayout, DeclaredOverride, DeclaredTier, EnvBands,
    EnvCommand, EnvFormat, EnvValue, EnvVar, FileSizeLimits, GitIdentity, Keybindings, LoadMode,
    Nested, Ports, ProjectRepository, RawTable, RepositoryCommon, Space, StandaloneRepository,
    Vendor, VendorModel, Workspace, WorkspaceConfig, space_dir,
};
pub use dashboard::detail::TableTarget;
pub use dashboard::plugin_manifest::{
    Failure as PluginFailure, FileFailure as PluginFileFailure, Scope as PluginScope,
};
pub use dashboard::plugins::{
    AdoptionRefusal, GrantFault, GrantStatus, MIGRATION_GUIDE, PluginAction, PluginLegacy,
    PluginObservation, PluginRegistry, PluginSource, Recheck, RecordProblem, RestartReason,
    SourceKind, SourceState, Unusable, resolve_plugins,
};
pub use dashboard::selection::{
    Captured as CapturedSelection, Context as SelectionContext, EnvironmentInfo, FocusIdentity,
    Refusal as SelectionRefusal, Repository as SelectionRepository, Selection as SelectedScope,
    WorkspaceInfo, Worktree as SelectionWorktree, capture as capture_selection,
    confirm as confirm_selection, resolve_scope as resolve_action_scope,
};
pub use dashboard::terminal::{
    Key, KeyCode, Modifiers, OpenError, OpenTerminal, Terminal, TerminalEvent,
};
pub use diagnostics::Diagnostics;
pub use env_create::worktree::{
    EnvWorktree, head_branch, run as reconcile_worktree, set_upstream, setting, tracking,
};
pub use env_destroy::{Inventory, Options, destroy};
pub use env_index::{
    Allocation, EnvIndexError, RegistryFinding, Reserved as ReservedSlot,
    allocate as allocate_index, findings,
};
pub use env_list::EnvListError;
pub use env_name::{Reserved, check};
pub use env_selection::{EnvRule, ReachError, known_env, reach};
pub use extensions::{
    Contribution, ExcludesFault, ExcludesKey, ExcludesPathFault, Extension, ExtensionKind,
    ExtensionManifest, ExtensionSet, ManifestError, Membership, RemovedManifestKey, SourceDirKey,
    adopts, exclude_lines::extra as extra_exclude_lines, load_manifest as load_extension_manifest,
    overlap, refresh_manifest, resolve as resolve_extensions,
};
pub use fan_out::{Group, Message, REMOTE_TASKS, STATUS_PROBES, Stream, fan_out};
pub use files::{
    Edit, LockGuard, OsFiles, OsProviderHost, ReadFiles, ScratchFile, ScratchFiles, WriteFiles,
};
pub use git::{
    GitFailure, Sha, ahead_of_main, branch_exists, checkout_branch, checkout_detached, clean,
    clone, common_dir, dirty, fetch, head, local_only, origin_url, pristine, push_default,
    set_config, set_push_default_upstream, stash_pop, stash_push, stashed, toplevel, tree, verify,
    worktree_add, worktree_add_new, worktree_list, worktree_remove,
};
pub use graph::{Graph, ModuleNode, build as build_graph, inspect as inspect_graph};
pub use harness::copies::{CopyStatus, OnDisk};
pub use harness::drift::{
    AgentDrift, AgentIssue, DriftError, SkillDrift, SkillIssue, SkillScope, agent_drift,
    skill_drift,
};
pub use harness::skills::{
    InstallError, SkillTarget, SourceSkill, install as install_skills, project_skills,
    retract_skills,
};
pub use harness::{PassOutcome, RetractOutcome};
pub use history::HistoryError;
pub use history::checkout::CheckoutError as HistoryCheckoutError;
pub use history::clean::{CleanError, Parse, Removed, list, parse as parse_clean, remove};
pub use history::reset::ResetError;
pub use history::{Branch, active_branch, commit, has_ref, safety_ref, unpushed};
pub use hooks::{Phase as HookPhase, Scope as HookScope, dispatch as dispatch_hooks};
pub use integration::{AutostashStep, Fallback, Integrated, integrate};
pub use lint::builtin::{CORE, effective_bytes, extractability, file_size, required_services};
pub use lint::ignore::{
    Exemptions, GlobError, IgnoreRule, Origin, Outcome as IgnoreOutcome, PathGlob,
    compile as compile_glob,
};
pub use lint::scopes::{
    Request as LintRequest, Resolution as LintResolution, Resolved, invocation_cwd, report_env,
    resolve as resolve_lint_scopes,
};
pub use lint::{LintEnd, LintError, LintEvent, LintSink, Summary, run as run_lint};
pub use logging::{Level, Log};
pub use managed_block::{Markers, Position, Shape, blocks, replace_or_insert, shape, strip};
pub use merge::MergeOptionError;
pub use nested::delegate::{DelegationOverflow, Slice, delegated, footprint, inherited, slice};
pub use nested::state::{
    NestedEnv, NestedMember, NestedState, ShapeFault, parse as parse_nested_state, reported_root,
};
pub use nested::{CHAIN, Nesting, Scrub, chain as nested_chain, child_environment};
pub use pins::advance::{Advanced, IntegrateCheckout, Integration, PullMode, advance};
pub use pins::materialize::materialize;
pub use pins::outcome::{PinOutcome, PinResult, rendered};
pub use pins::repin::{EventSink, PinEvent, RunEnd, repin};
pub use pins::resolve::{Resolution, resolve};
pub use pins::snapshot::{PinSnapshot, snapshot};
pub use pins::{PinError, Ports as PinPorts};
pub use process::{HoldPanics, Homes, Identity, Interrupts, Invocation, ProcessEnv, run};
pub use programs::{
    Call, Ended, Exchange, ExchangeLimits, Exchanged, Exit, Finished, ForegroundClaim,
    Group as ProcessGroup, OsPrograms, Outcome as ExchangeOutcome, Pacing, Program,
    Refusal as ExchangeRefusal, RunPrograms, Stdin, StreamError, TerminalLaunch, TerminalLoan,
};
pub use provision::events::{
    PlannedLeg, ProvisionEvent, ProvisionSink, TextStream as ProvisionTextStream, WarnKind,
    json as provision_json, text as provision_text,
};
pub use provision::execute::{
    CwdRun, Executed, HandlerOutcome, NotAttempted, PhaseOutcome, Precondition, Status, StepRef,
    Stop as ProvisionStop, run_leg,
};
pub use provision::plan::{
    Notice, Phase, PhaseScope, Plan as ProvisionPlan, Selector, ServiceToken, Shared, StagePlan,
    Step as ProvisionStep, build as build_plan, selector as parse_selector,
};
pub use provision::preview::{Unverified, run as preview_provision};
pub use provision::services::{
    CheckFailure, CheckOutcome, Started, check as check_required_services,
};
pub use provision::teardown::{StageEnd, Teardown, teardown};
pub use provision::{
    Action as ProvisionAction, CHAIN as PROVISION_CHAIN, CheckMode, Handler, HandlerScope, Request,
    Stage, parse_handlers,
};
pub use prune::{
    Entry, Orphan, OrphanKind, PruneEnd, PruneEvent, PruneSink, Request as PruneRequest, Retained,
    Scanned, Survey, prune, survey,
};
pub use push::PinnedScopeError;
pub use ref_tokens::{RefTokenError, expand};
pub use refresh::tracking_operand;
pub use refresh::{PullModeError, ScopeError};
pub use restack::execute::{
    Completed, Conflict as RestackConflict, Failure, Outcome, Report, Stop, execute,
};
pub use restack::{
    Chain, ChainError, Link, LinkRepo, Plan, PlanRefusal, Refusal, RestackError, Source, ancestor,
    branch, chain as restack_chain, fork, plan, rebasing, tip,
};
pub use scope_env::lookup::{
    LookupError, LookupFailure, LookupRequest, OutputFault, read_output, run_lookup,
};
pub use scope_env::resolve::{
    Lookups, PLACEHOLDER, ResolutionError, ScopeEnv, Unclaimed, Unresolved, UnresolvedCause,
    resolve as resolve_scope,
};
pub use scope_env::{
    Computed, Consumer, LaunchEnvironment, compute, launch_environment, print as print_env,
};
pub use scope_env::{EnvCommandError, IndexFault};
pub use scope_env::{
    Identity as ScopeIdentity, MANAGED_NAMES, Scope, WORKSPACE_SCOPE, identity, managed_variables,
};
pub use services::commands::{
    ServiceEnd, service_catalog, service_down, service_status, service_up,
};
pub use services::declarations::{
    DeclScope, Health as DeclHealth, HealthKind as DeclHealthKind, Port as DeclPort,
    Startup as DeclStartup, command_alias as decl_command_alias,
    cwd_inside_scope as decl_cwd_inside_scope, interactive_at_launch as decl_interactive_at_launch,
    interactive_for_checks as decl_interactive_for_checks,
    launch_directory as decl_launch_directory, malformed_references as decl_malformed_references,
    port_offset as decl_port_offset, references as decl_references,
    uptime_seconds as decl_uptime_seconds,
};
pub use services::dispatch::{
    CellOutcome, CellResult, DispatchError, DispatchPorts, Dispatched, PerDispatch, ScopeEnvs,
    Verb, dispatch, dispatch_with,
};
pub use services::docker::Docker;
pub use services::host::{
    FileId, HttpError, HttpGet, ProcStat, ProviderHost, Proxies, Signal, SignalError,
};
pub use services::logs::{LogBound, LogRequest, LogsEnd, logs as service_logs};
pub use services::observe::{Collected, Readiness, ReadyRule, await_ready, collect_status};
pub use services::process_compose::ProcessCompose;
pub use services::process_compose::config::RenderError;
pub use services::process_compose::declarations::{
    PcDeclarationError, PcFault, PcField, PcViolation,
};
pub use services::process_compose::instance::{
    CallEnvironment as PcCallEnvironment, ControlFailure as PcControlFailure,
    Instance as PcInstance, InstanceState as PcInstanceState, PcScope,
    ProcessInfo as PcProcessInfo, Supervisor as PcSupervisor, alive as pc_alive,
    inspect as pc_inspect, launch as pc_launch, lock_or_unlocked as pc_lock_or_unlocked,
    presence as pc_presence, read_state as pc_read_state, reap as pc_reap,
    record_identity as pc_record_identity, recover as pc_recover, socket_path as pc_socket_path,
    take_lock as pc_take_lock,
};
pub use services::process_compose::lifecycle::PcFailure;
pub use services::provider::{
    Backend, Closed, Declared as DeclaredService, DeclaredScope, DoctorCheck, EnvStatus, Health,
    Invocation as ProviderInvocation, LogOptions, LogRecord, LogSink, ObservationOwnership,
    ProviderFailure, ProviderFailureKind, RuntimeService, RuntimeUnavailable, ServiceProvider,
    ServiceStatus, State, StatusDocument, Tail, Target,
};
pub use services::restart::{RestartCall, Restarted, restart as service_restart};
pub use services::route::{Routed, Routing, route};
pub use services::tmux::declarations::{
    Axis as TmuxAxis, DeclarationError as TmuxDeclarationError,
    DeclarationFault as TmuxDeclarationFault, Declarations as TmuxDeclarations, Field as TmuxField,
    LogConfig as TmuxLogConfig, LogMode as TmuxLogMode, PaneTarget as TmuxPaneTarget,
    ServiceDecl as TmuxServiceDecl, TargetWhy as TmuxTargetWhy, Violation as TmuxViolation,
    env_file as tmux_env_file, load as tmux_load, validate as tmux_validate,
};
pub use services::tmux::{
    LaunchAction as TmuxLaunchAction, LaunchLine as TmuxLaunchLine, LogPattern as TmuxLogPattern,
    LogPatternError as TmuxLogPatternError, OsProcessTable as TmuxOsProcessTable,
    Ownership as TmuxOwnership, Pane as TmuxPane, ProcessError as TmuxProcessError,
    ProcessTable as TmuxProcessTable, ScopeSelection as TmuxScopeSelection,
    Selected as TmuxSelected, SessionName as TmuxSessionName, SessionRow as TmuxSessionRow,
    Terminated as TmuxTerminated, TerminationFailure as TmuxTerminationFailure, Tmux, TmuxClient,
    base_environment as tmux_base_environment, launch_line as tmux_launch_line,
    log_pattern as tmux_log_pattern, owned_scopes as tmux_owned_scopes,
    preflight as tmux_preflight, runtime_environment as tmux_runtime_environment,
    scope_environment as tmux_scope_environment, select_patterns as tmux_select_patterns,
    select_target as tmux_select_target, session_name as tmux_session_name,
    session_name_for as tmux_session_name_for, terminate as tmux_terminate,
};
pub use services::{
    IndexEntry, ProviderIndex, ReadDeclared, SourcedCheck, active, declared_index, doctor_checks,
};
pub use space::SpaceError;
pub use state_registry::{AllocateError, allocate as allocate_env, release};
pub use status::{
    CheckoutRow, EnvRow, HeadIdentity, Probed, ProjectRow, Snapshot, StatusError, Unseen,
    WorkspaceLevel, WorktreeRow, collect, exit_code, probe,
};
pub use targets::{
    Missing, Pattern, SelectError, Selected, Selection, Standalones, matches, missing_entries,
    parse, select, standalones, target_missing_events,
};
pub use termination::{
    AgentOverrideFault, BranchFault, ChoiceKey, CommandError, CommandFault, CommandField,
    ConfigError, ConfigFileName, ConfigValue, DashboardError, EntryIdent, EnvError, EnvNameError,
    EnvVarFault, FileCause, GitOperation, HookError, InternalError, KeySpecError, LintScopeError,
    MergedTable, ModelTierFault, NestedExcludedKey, NestedOnlyKey, ParseFault, PathField,
    ProvisionCause, ProvisionCommandError, ProvisionEntryError, RemovedKey, RepoError, RepoKind,
    RepoMessage, RepoRef, RepositoryFault, ReservedLocation, SelectionError, StatusCollectionError,
    StrictPhase, Termination, TokenFault, TomlParseError, TypedKey, UnsafeReason, Usage,
    UsageError, UsageRule, ValueType,
};
pub use topics::{ContextError, eager_text};
pub use trace::{
    COMMAND_ATTRIBUTE, CommandTracer, ENV_ATTRIBUTE, EXIT_CODE_ATTRIBUTE, HANDLER_ATTRIBUTE,
    NoTrace, OperationSpan, REPO_ATTRIBUTE, RootSpan, TraceConfig, TraceLog, TraceSettings,
    settings, span_name,
};
pub use workspace_exclude::{
    BlockChange, Eligible, Extra, Finalized, Located, finalize, locate, locate_for_write,
    write_block,
};
