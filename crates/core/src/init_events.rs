//! The vocabulary of reconciliation events: what a pass reports, and what it did.
//!
//! It sits below `bootstrap` and `harness`, which share it and call neither each other.

use crate::termination::Termination;

/// What reconciliation reports as it happens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitEvent {
    /// The target `projects/` or `standalone/` begins.
    TargetStarted {
        target: String,
    },
    TargetCompleted {
        target: String,
        success: bool,
    },
    /// `location` is the path the action concerns, and `detail` is as [`Action`] states.
    RepoAction {
        repo: String,
        location: String,
        action: Action,
        detail: String,
    },
    /// `error` is the rendered repo error, or the text of the I/O error.
    RepoError {
        repo: String,
        error: String,
    },
    /// A failure of the target itself rather than a repository within it.
    TargetError {
        target: String,
        error: String,
    },
    CmdStarted {
        repo: String,
        command: String,
    },
    /// One line of a command's stdout or stderr, without its line end.
    CmdOutputLine {
        repo: String,
        line: String,
    },
    /// `returncode` is the exit code, or minus the number of the signal.
    CmdCompleted {
        repo: String,
        command: String,
        returncode: i32,
    },
}

/// What was done to a repository or to the workspace. The `detail` of the event is empty unless stated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// `detail`: the hook phase. The location is the hook's working directory.
    HookRan,
    Cloned,
    Exists,
    /// `detail`: the appended entries joined by `, `.
    ExcludesUpdated,
    /// `detail`: the kind of the pin and the first 8 characters of its commit.
    Pinned,
    /// `detail`: what the workspace's exclude block now holds.
    WorkspaceExcludesUpdated,
    /// `detail`: the name of the extension block the workspace's exclude file gained.
    ExcludeBlockCreated,
    /// `detail`: the name of the extension block whose lines changed.
    ExcludeBlockUpdated,
    /// `detail`: the name of the extension block the workspace's exclude file lost.
    ExcludeBlockRemoved,
    AgentsMdUpdated,
    /// `detail`: the names of the rendered extensions, sorted and joined by `, `. The repo is `winter-extensions`
    /// and the location the file.
    AgentsWinterUpdated,
    WorktreeCreated,
    /// `detail`: the upstream.
    UpstreamInferred,
    /// `detail`: the changes written, joined by `, `.
    PinnedTrackingSet,
    WorktreeDetached,
    /// `detail`: the branch the worktree is on. The location is `<root>/<env>/<repo>`.
    WorktreeParked,
    /// The location is `<root>/<env>/<repo>`.
    WorktreeRemoved,
    /// The location is `<root>/<env>`.
    EnvRemoved,
    /// The location is `<root>/<env>/<repo>`.
    WouldRemoveWorktree,
    /// The location is `<root>/<env>`.
    WouldRemoveEnv,
    /// `detail`: the names, sorted and joined by `, `, of what the environment directory would still hold.
    WouldKeepEnv,
    /// `detail`: `/<env>/`, the pattern of the block. The location is the workspace exclude file.
    WouldRemoveWorkspaceExclude,
    /// `detail`: what became of the index of an environment whose directory was already gone, or on a dry run
    /// what would become of it.
    EnvMissing,
    /// `detail`: the names, sorted and joined by `, `, of what the environment directory still holds.
    EnvKept,
    /// `detail`: the environment of the nested workspace. The location is `<root>/<env>` under its root.
    WouldDestroyNestedEnv,
    /// The location is the root of the nested workspace.
    WouldStopNestedServices,
    /// `detail`: the old and the new index of the alias, `<from> -> <to>`. The `repo` is the environment, and
    /// the location the state file.
    IndexMoved,
    /// `detail`: `base_port <old> -> <new>`. The location is the nested workspace.
    NestedAllocationMoved,
    /// `detail`: each delegated key with its value, then the names of what was inherited. The location is the
    /// nested workspace.
    NestedOverlayWritten,
    /// `detail`: the child environment. The location is `<child root>/<env>`.
    NestedEnvDestroyed,
    /// The location is the nested workspace.
    NestedServicesStopped,
    /// The location is the provider, `service-<backend>`.
    ServicesStopped,
    /// The location is the removed state path.
    ServiceStateRemoved,
    /// `detail`: the stages, `data → resource`. The location is the environment.
    ProvisionTeardownStarted,
    /// The location is the stage.
    ProvisionSubtargetStarted,
    /// The location is the stage.
    ProvisionNoHandlers,
    /// `detail`: the handler's action. The location is `<source>/<stage>[<scope>]`.
    ProvisionHandlerDone,
    /// `detail`: the warning. The location is as [`Action::ProvisionHandlerDone`] gives.
    ProvisionHandlerWarn,
    /// `detail`: `<action>: <commands joined ' && '>`. The location is as [`Action::ProvisionHandlerDone`] gives.
    WouldProvisionTeardown,
    /// `detail`: `ok` or `error`. The location is the environment.
    ProvisionTeardownFinished,
    /// `detail`: the warning. The repo is the extension's name and the location its source.
    ExtensionWarning,
    SkillCreated,
    SkillUpdated,
    SkillRemoved,
    AgentCreated,
    AgentUpdated,
    AgentRemoved,
    AgentParseWarning,
    AgentRenderWarning,
    /// `detail`: the overrides whose agent no installed agent is named after, each quoted and joined by `, `, with
    /// the advice to fix or remove them. The repo is `agent_model_overrides` and the location empty.
    AgentOverrideWarning,
    /// `detail`: the workspace prefix and skill count.
    WorkspaceSkillsInstalled,
}

impl Action {
    /// The action name in a reconciliation event's JSON representation.
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::HookRan => "hook_ran",
            Self::Cloned => "cloned",
            Self::Exists => "exists",
            Self::ExcludesUpdated => "excludes_updated",
            Self::Pinned => "pinned",
            Self::WorkspaceExcludesUpdated => "workspace_excludes_updated",
            Self::ExcludeBlockCreated => "exclude_block_created",
            Self::ExcludeBlockUpdated => "exclude_block_updated",
            Self::ExcludeBlockRemoved => "exclude_block_removed",
            Self::AgentsMdUpdated => "agents_md_updated",
            Self::AgentsWinterUpdated => "agents_winter_updated",
            Self::WorktreeCreated => "worktree_created",
            Self::UpstreamInferred => "upstream_inferred",
            Self::PinnedTrackingSet => "pinned_tracking_set",
            Self::WorktreeDetached => "worktree_detached",
            Self::WorktreeParked => "worktree_parked",
            Self::WorktreeRemoved => "worktree_removed",
            Self::EnvRemoved => "env_removed",
            Self::WouldRemoveWorktree => "would_remove_worktree",
            Self::WouldRemoveEnv => "would_remove_env",
            Self::WouldKeepEnv => "would_keep_env",
            Self::WouldRemoveWorkspaceExclude => "would_remove_workspace_exclude",
            Self::EnvMissing => "env_missing",
            Self::EnvKept => "env_kept",
            Self::WouldDestroyNestedEnv => "would_destroy_nested_env",
            Self::WouldStopNestedServices => "would_stop_nested_workspace_services",
            Self::IndexMoved => "index_moved",
            Self::NestedAllocationMoved => "nested_allocation_moved",
            Self::NestedOverlayWritten => "nested_overlay_written",
            Self::NestedEnvDestroyed => "nested_env_destroyed",
            Self::NestedServicesStopped => "nested_workspace_services_stopped",
            Self::ServicesStopped => "services_stopped",
            Self::ServiceStateRemoved => "service_state_removed",
            Self::ProvisionTeardownStarted => "provision_teardown_started",
            Self::ProvisionSubtargetStarted => "provision_subtarget_started",
            Self::ProvisionNoHandlers => "provision_no_handlers",
            Self::ProvisionHandlerDone => "provision_handler_done",
            Self::ProvisionHandlerWarn => "provision_handler_warn",
            Self::WouldProvisionTeardown => "would_provision_teardown",
            Self::ProvisionTeardownFinished => "provision_teardown_finished",
            Self::ExtensionWarning => "extension_warning",
            Self::SkillCreated => "skill_created",
            Self::SkillUpdated => "skill_updated",
            Self::SkillRemoved => "skill_removed",
            Self::AgentCreated => "agent_created",
            Self::AgentUpdated => "agent_updated",
            Self::AgentRemoved => "agent_removed",
            Self::AgentParseWarning => "agent_parse_warning",
            Self::AgentRenderWarning => "agent_render_warning",
            Self::AgentOverrideWarning => "agent_override_warning",
            Self::WorkspaceSkillsInstalled => "workspace_skills_installed",
        }
    }
}

/// Delivers one event; a refusal ends the pass.
pub type Emit<'a> = dyn FnMut(InitEvent) -> Result<(), Termination> + 'a;
