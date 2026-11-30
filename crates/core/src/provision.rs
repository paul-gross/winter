//! Provisioning: the handlers the workspace configuration declares, and what one `provision` or `clean`
//! invocation asks of them.

use std::fmt;

pub(crate) mod events;
pub(crate) mod execute;
pub(crate) mod plan;
pub(crate) mod preview;
pub(crate) mod services;
pub(crate) mod teardown;

/// One stage of provisioning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Dependency,
    Resource,
    Data,
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Dependency => "dependency",
            Self::Resource => "resource",
            Self::Data => "data",
        })
    }
}

/// Every stage, in the order a run takes them.
pub const CHAIN: [Stage; 3] = [Stage::Dependency, Stage::Resource, Stage::Data];

/// What a handler runs once for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandlerScope {
    Workspace,
    Environment,
    Worktree,
}

impl fmt::Display for HandlerScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Workspace => "workspace",
            Self::Environment => "feature-environment",
            Self::Worktree => "feature-worktree",
        })
    }
}

/// What a run does with each handler it selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Apply,
    Destroy,
    Reset,
    Clean,
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Apply => "apply",
            Self::Destroy => "destroy",
            Self::Reset => "reset",
            Self::Clean => "clean",
        })
    }
}

/// One `[[provision.<stage>]]` entry. No command of it is an empty list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handler {
    pub stage: Stage,
    /// The position within its stage's list, from 0, in declaration order.
    pub index: usize,
    pub scope: HandlerScope,
    pub name: Option<String>,
    pub apply: Vec<String>,
    pub destroy: Option<Vec<String>>,
    pub reset: Option<Vec<String>>,
    pub clean: Option<Vec<String>>,
    /// The tokens as declared, not yet validated.
    pub required_services: Vec<String>,
    pub project: Option<String>,
}

impl Handler {
    /// What a run calls the handler: `project/<stage>[<scope>]`. Two unnamed handlers of one stage and scope
    /// share it.
    pub fn label(&self) -> String {
        format!("project/{}[{}]", self.stage, self.scope)
    }
}

/// What one invocation of `provision` or `clean` asks for. Preview and execution select from the same value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The environment patterns, as given.
    pub patterns: Vec<String>,
    /// The one stage to run in place of [`CHAIN`].
    pub stage: Option<Stage>,
    pub action: Action,
    pub seed: bool,
    /// The selector of one named handler, as given and not yet parsed.
    pub name: Option<String>,
    pub service_check: CheckMode,
    pub dry_run: bool,
}

/// Whether the services a stage requires are checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckMode {
    Run,
    /// Not run, and named as bypassed in the result.
    Bypass,
    /// No stage requires a service.
    Off,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handler(index: usize, stage: Stage, scope: HandlerScope) -> Handler {
        Handler {
            stage,
            index,
            scope,
            name: None,
            apply: vec!["true".to_owned()],
            destroy: None,
            reset: None,
            clean: None,
            required_services: Vec::new(),
            project: None,
        }
    }

    #[test]
    fn a_label_is_the_project_source_the_stage_and_the_scope() {
        for (stage, scope, label) in [
            (
                Stage::Dependency,
                HandlerScope::Workspace,
                "project/dependency[workspace]",
            ),
            (
                Stage::Resource,
                HandlerScope::Environment,
                "project/resource[feature-environment]",
            ),
            (
                Stage::Data,
                HandlerScope::Worktree,
                "project/data[feature-worktree]",
            ),
        ] {
            assert_eq!(handler(0, stage, scope).label(), label);
        }
    }

    #[test]
    fn two_unnamed_handlers_of_one_stage_and_scope_share_a_label() {
        let first = handler(0, Stage::Data, HandlerScope::Worktree);
        let second = handler(1, Stage::Data, HandlerScope::Worktree);

        assert_eq!(first.label(), second.label());
    }

    #[test]
    fn the_chain_is_dependency_resource_data() {
        assert_eq!(CHAIN, [Stage::Dependency, Stage::Resource, Stage::Data]);
        assert_eq!(
            CHAIN.map(|stage| stage.to_string()),
            ["dependency", "resource", "data"]
        );
    }

    #[test]
    fn an_action_renders_as_its_name() {
        assert_eq!(
            [Action::Apply, Action::Destroy, Action::Reset, Action::Clean]
                .map(|action| action.to_string()),
            ["apply", "destroy", "reset", "clean"]
        );
    }
}
