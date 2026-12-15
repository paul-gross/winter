//! What one provision invocation will do, decided before anything runs.
//!
//! Preview and execution read the one [`Plan`], built from the declared handlers and the request alone.

use std::fmt;

use crate::provision::{Action, CHAIN, CheckMode, Handler, HandlerScope, Request, Stage};
use crate::scope_env::WORKSPACE_SCOPE;
use crate::termination::{ProvisionCommandError, TokenFault};

/// The scope token each selector begins with.
const SCOPE_TOKENS: [(&str, HandlerScope); 3] = [
    ("workspace", HandlerScope::Workspace),
    ("feature", HandlerScope::Environment),
    ("worktree", HandlerScope::Worktree),
];

/// One named handler, as `--name` selects it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selector {
    pub scope: HandlerScope,
    pub name: String,
}

/// Reads `<scope>.<name>`. Only the first `.` splits, so the name may hold more.
pub fn selector(text: &str) -> Result<Selector, ProvisionCommandError> {
    let parts = text
        .split_once('.')
        .filter(|(token, name)| !token.is_empty() && !name.is_empty());
    let Some((token, name)) = parts else {
        return Err(ProvisionCommandError::SelectorShape {
            selector: text.to_owned(),
        });
    };
    let Some(&(_, scope)) = SCOPE_TOKENS.iter().find(|(known, _)| *known == token) else {
        return Err(ProvisionCommandError::SelectorScope {
            selector: text.to_owned(),
            token: token.to_owned(),
        });
    };
    Ok(Selector {
        scope,
        name: name.to_owned(),
    })
}

/// The text `selector` was read from.
fn text(selector: &Selector) -> String {
    let token = SCOPE_TOKENS
        .iter()
        .find(|(_, scope)| *scope == selector.scope)
        .map_or("", |&(token, _)| token);
    format!("{token}.{}", selector.name)
}

/// One service a stage requires, declared as `<scope>/<service>`. In [`Plan::phases`] of a plan built under
/// [`CheckMode::Run`] the scope is `workspace` or the phase's environment and neither part is empty. A token under
/// [`CheckMode::Bypass`], or in [`Plan::missing`], is not validated: either part may be empty, and the scope any text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceToken {
    pub scope: String,
    pub service: String,
}

/// `<scope>/<service>`, and the service alone under an empty scope, so that a token declared with no `/` is shown
/// as declared. One that begins with `/` reads the same, and is shown without it.
impl fmt::Display for ServiceToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.scope.is_empty() {
            write!(f, "{}/", self.scope)?;
        }
        f.write_str(&self.service)
    }
}

/// Splits a declared token at its first `/`. A token with none is the service whole, under an empty scope, so it reads
/// the same as one that begins with `/`.
pub(crate) fn token(raw: &str) -> ServiceToken {
    let (scope, service) = raw.split_once('/').unwrap_or(("", raw));
    ServiceToken {
        scope: scope.to_owned(),
        service: service.to_owned(),
    }
}

/// What the handlers of one phase run for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhaseScope {
    Workspace,
    Env(String),
}

/// Everything one invocation will do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub action: Action,
    /// The same list for every phase.
    pub stages: Vec<Stage>,
    /// The Workspace phase, when there is one, first; then the Env phases.
    pub phases: Vec<Phase>,
    /// The selected names that exist.
    pub envs: Vec<String>,
    /// The Env phases of the missing names, in selection order; never run.
    pub missing: Vec<Phase>,
    pub service_check: CheckMode,
    /// Every parsed handler, in stage then declaration order; [`Step::handler`] indexes it.
    pub handlers: Vec<Handler>,
}

/// One scope's share of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Phase {
    pub scope: PhaseScope,
    /// One per entry of [`Plan::stages`].
    pub stages: Vec<StagePlan>,
}

/// One stage of one phase. A stage with no step is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagePlan {
    pub stage: Stage,
    pub steps: Vec<Step>,
    /// The services to check before the steps run: the distinct ones of the acting steps' handlers.
    pub required: Vec<ServiceToken>,
}

/// One handler of one stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// An index into [`Plan::handlers`].
    pub handler: usize,
    pub notice: Option<Notice>,
    /// The actions run, in order; when empty the handler runs nothing.
    pub legs: Vec<Action>,
}

impl Step {
    /// Whether the handler runs anything.
    pub fn acting(&self) -> bool {
        !self.legs.is_empty()
    }
}

/// Why a step does other than the action asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    NoDestroy,
    NoClean,
    ResetDegraded,
    SharedSkipped,
}

impl Notice {
    /// The wording, `name` being the handler's.
    pub fn message(&self, name: Option<&str>) -> String {
        match (self, name) {
            (Self::NoDestroy, _) => "no destroy command declared — skipping".to_owned(),
            (Self::NoClean, _) => "no clean command declared — skipping".to_owned(),
            (Self::ResetDegraded, _) => {
                "no reset or destroy command declared — degrading to apply".to_owned()
            }
            (Self::SharedSkipped, Some(name)) => format!(
                "workspace-scope handler shared by every environment — skipped; select it with --name workspace.{name}"
            ),
            (Self::SharedSkipped, None) => {
                "workspace-scope handler shared by every environment — skipped; it has no name, so no selector reaches it"
                    .to_owned()
            }
        }
    }
}

/// Whether a plan holds the Workspace phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shared {
    /// `provision` and `provision clean`.
    Run,
    /// No Workspace phase. Each [`Notice::SharedSkipped`] step it would hold is put, in the same order, at the head
    /// of its stage in every Env phase, and a workspace-scope step of any other kind is dropped.
    Omit,
}

/// The steps of one stage, before they are laid out into phases.
struct Selected {
    stage: Stage,
    workspace: Vec<Step>,
    env: Vec<Step>,
}

/// Plans `request` over `handlers`, for the environments `envs` that exist and the ones `missing`. Under
/// [`CheckMode::Run`] a required-service token that is wrong for a phase refuses the whole plan.
pub fn build(
    handlers: &[Handler],
    request: &Request,
    shared: Shared,
    selector: Option<&Selector>,
    envs: &[String],
    missing: &[String],
) -> Result<Plan, ProvisionCommandError> {
    let named = selector
        .map(|selector| resolve(handlers, request.stage, selector))
        .transpose()?;
    let stages = match (named, request.seed, request.stage) {
        (Some((_, handler)), _, _) => vec![handler.stage],
        (None, true, _) => vec![Stage::Resource, Stage::Data],
        (None, false, Some(stage)) => vec![stage],
        (None, false, None) => CHAIN.to_vec(),
    };
    let action = if request.seed {
        Action::Apply
    } else {
        request.action
    };
    let named_index = named.map(|(index, _)| index);
    let selected: Vec<Selected> = stages
        .iter()
        .map(|&stage| select(handlers, stage, action, named_index))
        .collect();

    let env_phase = |env: &String| Phase {
        scope: PhaseScope::Env(env.clone()),
        stages: selected
            .iter()
            .map(|selected| {
                let steps = match shared {
                    Shared::Run => selected.env.clone(),
                    Shared::Omit => selected
                        .workspace
                        .iter()
                        .filter(|step| step.notice == Some(Notice::SharedSkipped))
                        .chain(&selected.env)
                        .cloned()
                        .collect(),
                };
                stage_plan(handlers, request.service_check, selected.stage, steps)
            })
            .collect(),
    };
    let mut phases = Vec::new();
    if shared == Shared::Run && selected.iter().any(|stage| !stage.workspace.is_empty()) {
        phases.push(Phase {
            scope: PhaseScope::Workspace,
            stages: selected
                .iter()
                .map(|selected| {
                    let steps = selected.workspace.clone();
                    stage_plan(handlers, request.service_check, selected.stage, steps)
                })
                .collect(),
        });
    }
    if !named.is_some_and(|(_, handler)| handler.scope == HandlerScope::Workspace) {
        phases.extend(envs.iter().map(env_phase));
    }
    let missing = missing.iter().map(env_phase).collect();
    if request.service_check == CheckMode::Run {
        validate(handlers, &phases)?;
    }

    Ok(Plan {
        action,
        stages,
        phases,
        envs: envs.to_vec(),
        missing,
        service_check: request.service_check,
        handlers: handlers.to_vec(),
    })
}

/// The handler `selector` names, in any stage, with its index.
fn resolve<'a>(
    handlers: &'a [Handler],
    given: Option<Stage>,
    selector: &Selector,
) -> Result<(usize, &'a Handler), ProvisionCommandError> {
    let found = handlers.iter().enumerate().find(|(_, handler)| {
        handler.scope == selector.scope && handler.name.as_deref() == Some(&selector.name)
    });
    let Some((index, handler)) = found else {
        return Err(ProvisionCommandError::SelectorUnmatched {
            selector: text(selector),
            scope: selector.scope,
            name: selector.name.clone(),
        });
    };
    match given {
        Some(given) if given != handler.stage => Err(ProvisionCommandError::SelectorStage {
            selector: text(selector),
            resolved: handler.stage,
            given,
        }),
        _ => Ok((index, handler)),
    }
}

/// The steps of `stage`: workspace, then feature-environment, then feature-worktree handlers, each in declaration
/// order. With `named`, that handler alone.
fn select(handlers: &[Handler], stage: Stage, action: Action, named: Option<usize>) -> Selected {
    let mut candidates: Vec<(usize, &Handler)> = handlers
        .iter()
        .enumerate()
        .filter(|&(index, handler)| handler.stage == stage && named.is_none_or(|n| n == index))
        .collect();
    candidates.sort_by_key(|(_, handler)| (rank(handler.scope), handler.index));

    let mut selected = Selected {
        stage,
        workspace: Vec::new(),
        env: Vec::new(),
    };
    for (index, handler) in candidates {
        let Some(step) = step(index, handler, action, named.is_some()) else {
            continue;
        };
        if handler.scope != HandlerScope::Workspace {
            selected.env.push(step);
        } else if named.is_some() || action == Action::Apply {
            selected.workspace.push(step);
        } else {
            // A destructive action reaches what every environment shares only by name.
            selected.workspace.push(Step {
                handler: index,
                notice: Some(Notice::SharedSkipped),
                legs: Vec::new(),
            });
        }
    }
    selected
}

fn rank(scope: HandlerScope) -> u8 {
    match scope {
        HandlerScope::Workspace => 0,
        HandlerScope::Environment => 1,
        HandlerScope::Worktree => 2,
    }
}

/// What `action` does with one handler; `None` when the action does not select it.
fn step(index: usize, handler: &Handler, action: Action, named: bool) -> Option<Step> {
    let (legs, notice) = match action {
        Action::Apply => (vec![Action::Apply], None),
        Action::Destroy if handler.destroy.is_some() => (vec![Action::Destroy], None),
        Action::Destroy => (Vec::new(), Some(Notice::NoDestroy)),
        Action::Reset if handler.reset.is_some() => (vec![Action::Reset], None),
        Action::Reset if handler.destroy.is_some() => (vec![Action::Destroy, Action::Apply], None),
        Action::Reset => (vec![Action::Apply], Some(Notice::ResetDegraded)),
        Action::Clean if handler.clean.is_some() => (vec![Action::Clean], None),
        Action::Clean if named => (Vec::new(), Some(Notice::NoClean)),
        Action::Clean => return None,
    };
    Some(Step {
        handler: index,
        notice,
        legs,
    })
}

fn stage_plan(handlers: &[Handler], check: CheckMode, stage: Stage, steps: Vec<Step>) -> StagePlan {
    let mut required = Vec::new();
    if check != CheckMode::Off {
        let declared = steps
            .iter()
            .filter(|step| step.acting())
            .flat_map(|step| &handlers[step.handler].required_services);
        for raw in declared {
            let token = token(raw);
            if !required.contains(&token) {
                required.push(token);
            }
        }
    }
    StagePlan {
        stage,
        steps,
        required,
    }
}

/// Refuses the first wrong token of an acting step, in phase, stage, step, then token order.
fn validate(handlers: &[Handler], phases: &[Phase]) -> Result<(), ProvisionCommandError> {
    for phase in phases {
        let acting = phase
            .stages
            .iter()
            .flat_map(|stage| &stage.steps)
            .filter(|step| step.acting());
        for step in acting {
            let handler = &handlers[step.handler];
            for raw in &handler.required_services {
                if let Some(fault) = fault(raw, &phase.scope) {
                    return Err(ProvisionCommandError::ServiceToken {
                        label: handler.label(),
                        name: handler.name.clone(),
                        token: raw.clone(),
                        fault,
                    });
                }
            }
        }
    }
    Ok(())
}

/// What is wrong with the token `raw` in a phase of `phase`.
fn fault(raw: &str, phase: &PhaseScope) -> Option<TokenFault> {
    let parts = raw
        .split_once('/')
        .filter(|(scope, service)| !scope.is_empty() && !service.is_empty());
    let Some((scope, _)) = parts else {
        return Some(TokenFault::Shape);
    };
    match phase {
        _ if scope == WORKSPACE_SCOPE => None,
        PhaseScope::Env(env) if env == scope => None,
        PhaseScope::Env(_) => Some(TokenFault::OtherEnv {
            env: scope.to_owned(),
        }),
        PhaseScope::Workspace => Some(TokenFault::EnvInWorkspacePhase {
            env: scope.to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handler(index: usize, stage: Stage, scope: HandlerScope, name: &str) -> Handler {
        Handler {
            stage,
            index,
            scope,
            name: (!name.is_empty()).then(|| name.to_owned()),
            apply: command(),
            destroy: None,
            reset: None,
            clean: None,
            required_services: Vec::new(),
            project: None,
        }
    }

    fn command() -> Vec<String> {
        vec!["true".to_owned()]
    }

    fn request(action: Action) -> Request {
        Request {
            patterns: Vec::new(),
            stage: None,
            action,
            seed: false,
            name: None,
            service_check: CheckMode::Run,
            dry_run: false,
        }
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|&name| name.to_owned()).collect()
    }

    fn plan_with(
        handlers: &[Handler],
        request: &Request,
        shared: Shared,
        name: &str,
        envs: &[&str],
        missing: &[&str],
    ) -> Result<Plan, ProvisionCommandError> {
        let named = (!name.is_empty()).then(|| selector(name).expect("a selector"));
        build(
            handlers,
            request,
            shared,
            named.as_ref(),
            &names(envs),
            &names(missing),
        )
    }

    fn plan(handlers: &[Handler], action: Action, name: &str) -> Plan {
        plan_with(
            handlers,
            &request(action),
            Shared::Run,
            name,
            &["alpha", "beta"],
            &[],
        )
        .expect("a plan")
    }

    fn scopes(phases: &[Phase]) -> Vec<PhaseScope> {
        phases.iter().map(|phase| phase.scope.clone()).collect()
    }

    fn env(name: &str) -> PhaseScope {
        PhaseScope::Env(name.to_owned())
    }

    fn steps(phase: &Phase) -> Vec<&Step> {
        phase.stages.iter().flat_map(|stage| &stage.steps).collect()
    }

    fn handlers_of(phase: &Phase) -> Vec<usize> {
        steps(phase).iter().map(|step| step.handler).collect()
    }

    /// An unnamed and a named workspace handler, an environment one, and a worktree one, all of one stage.
    fn mixed() -> Vec<Handler> {
        let mut handlers = vec![
            handler(0, Stage::Resource, HandlerScope::Workspace, ""),
            handler(1, Stage::Resource, HandlerScope::Workspace, "db"),
            handler(2, Stage::Resource, HandlerScope::Environment, "app"),
            handler(3, Stage::Resource, HandlerScope::Worktree, ""),
        ];
        for handler in &mut handlers {
            handler.destroy = Some(command());
        }
        handlers
    }

    #[test]
    fn a_selector_without_two_parts_is_refused() {
        for text in ["db", "workspace.", ".db", ""] {
            assert_eq!(
                selector(text),
                Err(ProvisionCommandError::SelectorShape {
                    selector: text.to_owned()
                })
            );
        }
    }

    #[test]
    fn a_selector_of_an_unknown_scope_is_refused() {
        assert_eq!(
            selector("infra.db"),
            Err(ProvisionCommandError::SelectorScope {
                selector: "infra.db".to_owned(),
                token: "infra".to_owned(),
            })
        );
    }

    #[test]
    fn only_the_first_dot_splits_a_selector() {
        let handlers = [handler(0, Stage::Data, HandlerScope::Environment, "a.b")];

        assert_eq!(
            selector("feature.a.b"),
            Ok(Selector {
                scope: HandlerScope::Environment,
                name: "a.b".to_owned(),
            })
        );
        let plan = plan(&handlers, Action::Apply, "feature.a.b");
        assert_eq!(handlers_of(&plan.phases[0]), [0]);
    }

    #[test]
    fn a_name_no_handler_of_the_scope_has_is_refused() {
        let handlers = mixed();

        let refused = plan_with(
            &handlers,
            &request(Action::Apply),
            Shared::Run,
            "worktree.app",
            &["alpha"],
            &[],
        );

        assert_eq!(
            refused,
            Err(ProvisionCommandError::SelectorUnmatched {
                selector: "worktree.app".to_owned(),
                scope: HandlerScope::Worktree,
                name: "app".to_owned(),
            })
        );
    }

    #[test]
    fn a_named_handler_of_another_stage_than_asked_is_refused() {
        let handlers = mixed();
        let mut asked = request(Action::Apply);
        asked.stage = Some(Stage::Data);

        let refused = plan_with(
            &handlers,
            &asked,
            Shared::Run,
            "feature.app",
            &["alpha"],
            &[],
        );

        assert_eq!(
            refused,
            Err(ProvisionCommandError::SelectorStage {
                selector: "feature.app".to_owned(),
                resolved: Stage::Resource,
                given: Stage::Data,
            })
        );
    }

    #[test]
    fn the_stages_follow_the_name_then_the_seed_then_the_stage() {
        let handlers = mixed();
        assert_eq!(
            plan(&handlers, Action::Apply, "feature.app").stages,
            [Stage::Resource]
        );
        assert_eq!(plan(&handlers, Action::Apply, "").stages, CHAIN);

        let mut seeded = request(Action::Destroy);
        seeded.seed = true;
        seeded.stage = Some(Stage::Resource);
        let seeded =
            plan_with(&handlers, &seeded, Shared::Run, "", &["alpha"], &[]).expect("a plan");
        assert_eq!(seeded.stages, [Stage::Resource, Stage::Data]);
        assert_eq!(seeded.action, Action::Apply);

        let mut staged = request(Action::Apply);
        staged.stage = Some(Stage::Data);
        let staged =
            plan_with(&handlers, &staged, Shared::Run, "", &["alpha"], &[]).expect("a plan");
        assert_eq!(staged.stages, [Stage::Data]);
    }

    #[test]
    fn apply_runs_each_workspace_handler_once_before_every_environment() {
        let plan = plan(&mixed(), Action::Apply, "");

        assert_eq!(
            scopes(&plan.phases),
            [PhaseScope::Workspace, env("alpha"), env("beta")]
        );
        assert_eq!(handlers_of(&plan.phases[0]), [0, 1]);
        assert_eq!(handlers_of(&plan.phases[1]), [2, 3]);
        assert_eq!(handlers_of(&plan.phases[2]), [2, 3]);
        assert_eq!(plan.envs, ["alpha", "beta"]);
    }

    #[test]
    fn each_notice_has_its_wording() {
        for (notice, name, message) in [
            (
                Notice::NoDestroy,
                Some("db"),
                "no destroy command declared — skipping",
            ),
            (
                Notice::NoClean,
                Some("db"),
                "no clean command declared — skipping",
            ),
            (
                Notice::ResetDegraded,
                Some("db"),
                "no reset or destroy command declared — degrading to apply",
            ),
            (
                Notice::SharedSkipped,
                Some("db"),
                "workspace-scope handler shared by every environment — skipped; select it with --name workspace.db",
            ),
            (
                Notice::SharedSkipped,
                None,
                "workspace-scope handler shared by every environment — skipped; it has no name, so no selector reaches it",
            ),
        ] {
            assert_eq!(notice.message(name), message);
        }
    }

    #[test]
    fn destroy_without_a_name_skips_what_every_environment_shares() {
        let handlers = mixed();
        let plan = plan(&handlers, Action::Destroy, "");

        let shared = steps(&plan.phases[0]);
        assert_eq!(plan.phases[0].scope, PhaseScope::Workspace);
        assert_eq!(shared.len(), 2);
        for step in &shared {
            assert_eq!(step.notice, Some(Notice::SharedSkipped));
            assert!(!step.acting());
        }
        let messages: Vec<String> = shared
            .iter()
            .map(|step| Notice::SharedSkipped.message(plan.handlers[step.handler].name.as_deref()))
            .collect();
        assert_eq!(
            messages,
            [
                "workspace-scope handler shared by every environment — skipped; it has no name, so no selector reaches it",
                "workspace-scope handler shared by every environment — skipped; select it with --name workspace.db",
            ]
        );
    }

    #[test]
    fn a_named_workspace_handler_has_no_environment_phase() {
        let plan = plan(&mixed(), Action::Destroy, "workspace.db");

        assert_eq!(scopes(&plan.phases), [PhaseScope::Workspace]);
        assert_eq!(
            steps(&plan.phases[0]),
            [&Step {
                handler: 1,
                notice: None,
                legs: vec![Action::Destroy],
            }]
        );
    }

    #[test]
    fn a_named_environment_handler_has_no_workspace_phase() {
        let plan = plan(&mixed(), Action::Apply, "feature.app");

        assert_eq!(scopes(&plan.phases), [env("alpha"), env("beta")]);
        for phase in &plan.phases {
            assert_eq!(handlers_of(phase), [2]);
        }
    }

    #[test]
    fn an_omitted_workspace_phase_puts_its_skipped_steps_at_the_head_of_each_environment_stage() {
        let mut handlers = mixed();
        handlers.push(handler(0, Stage::Data, HandlerScope::Environment, ""));
        handlers.push(handler(1, Stage::Data, HandlerScope::Workspace, ""));

        let plan = plan_with(
            &handlers,
            &request(Action::Destroy),
            Shared::Omit,
            "",
            &["alpha", "beta"],
            &[],
        )
        .expect("a plan");

        assert_eq!(scopes(&plan.phases), [env("alpha"), env("beta")]);
        for phase in &plan.phases {
            let stages: Vec<Vec<(usize, bool)>> = phase
                .stages
                .iter()
                .map(|stage| {
                    stage
                        .steps
                        .iter()
                        .map(|step| (step.handler, step.notice == Some(Notice::SharedSkipped)))
                        .collect()
                })
                .collect();
            assert_eq!(
                stages,
                [
                    vec![],
                    vec![(0, true), (1, true), (2, false), (3, false)],
                    vec![(5, true), (4, false)],
                ]
            );
        }
    }

    #[test]
    fn a_missing_environment_has_a_phase_apart_from_those_that_run() {
        for (name, expected) in [("", vec![2, 3]), ("workspace.db", Vec::new())] {
            let plan = plan_with(
                &mixed(),
                &request(Action::Apply),
                Shared::Run,
                name,
                &["alpha"],
                &["gamma"],
            )
            .expect("a plan");

            assert_eq!(plan.envs, ["alpha"]);
            assert!(!scopes(&plan.phases).contains(&env("gamma")));
            assert_eq!(scopes(&plan.missing), [env("gamma")]);
            assert_eq!(plan.missing[0].stages.len(), plan.stages.len());
            assert_eq!(handlers_of(&plan.missing[0]), expected);
        }
    }

    #[test]
    fn a_stage_orders_by_scope_then_declaration() {
        let handlers = [
            handler(3, Stage::Data, HandlerScope::Worktree, ""),
            handler(2, Stage::Data, HandlerScope::Environment, ""),
            handler(5, Stage::Data, HandlerScope::Workspace, ""),
            handler(0, Stage::Data, HandlerScope::Worktree, ""),
            handler(4, Stage::Data, HandlerScope::Environment, ""),
            handler(1, Stage::Data, HandlerScope::Workspace, ""),
        ];

        let plan = plan(&handlers, Action::Apply, "");

        let indices = |phase: &Phase| -> Vec<usize> {
            handlers_of(phase)
                .iter()
                .map(|&handler| plan.handlers[handler].index)
                .collect()
        };
        assert_eq!(indices(&plan.phases[0]), [1, 5]);
        assert_eq!(indices(&plan.phases[1]), [2, 4, 0, 3]);
    }

    #[test]
    fn each_action_gives_a_handler_its_legs_and_notice() {
        let bare = handler(0, Stage::Data, HandlerScope::Environment, "db");
        let mut destroys = bare.clone();
        destroys.destroy = Some(command());
        let mut resets = destroys.clone();
        resets.reset = Some(command());

        for (declared, action, legs, notice) in [
            (&bare, Action::Apply, vec![Action::Apply], None),
            (&resets, Action::Reset, vec![Action::Reset], None),
            (
                &destroys,
                Action::Reset,
                vec![Action::Destroy, Action::Apply],
                None,
            ),
            (
                &bare,
                Action::Reset,
                vec![Action::Apply],
                Some(Notice::ResetDegraded),
            ),
            (&destroys, Action::Destroy, vec![Action::Destroy], None),
            (&bare, Action::Destroy, Vec::new(), Some(Notice::NoDestroy)),
        ] {
            let plan = plan(std::slice::from_ref(declared), action, "");

            let expected = Step {
                handler: 0,
                notice,
                legs,
            };
            assert_eq!(steps(&plan.phases[0]), [&expected], "{action}");
        }
    }

    #[test]
    fn clean_selects_a_handler_with_no_clean_by_name_alone() {
        let mut cleans = handler(0, Stage::Data, HandlerScope::Environment, "cache");
        cleans.clean = Some(command());
        let handlers = [
            cleans,
            handler(1, Stage::Data, HandlerScope::Environment, "db"),
            handler(2, Stage::Data, HandlerScope::Workspace, ""),
        ];

        let unnamed = plan(&handlers, Action::Clean, "");
        assert_eq!(scopes(&unnamed.phases), [env("alpha"), env("beta")]);
        assert_eq!(handlers_of(&unnamed.phases[0]), [0]);
        assert_eq!(steps(&unnamed.phases[0])[0].legs, [Action::Clean]);

        let named = plan(&handlers, Action::Clean, "feature.db");
        assert_eq!(
            steps(&named.phases[0]),
            [&Step {
                handler: 1,
                notice: Some(Notice::NoClean),
                legs: Vec::new(),
            }]
        );
    }

    #[test]
    fn a_stage_with_no_step_stays_in_the_plan() {
        let plan = plan(&mixed(), Action::Apply, "");

        for phase in &plan.phases {
            let stages: Vec<Stage> = phase.stages.iter().map(|stage| stage.stage).collect();
            assert_eq!(stages, CHAIN);
            assert!(phase.stages[0].steps.is_empty());
        }
    }

    fn requiring(index: usize, scope: HandlerScope, name: &str, tokens: &[&str]) -> Handler {
        let mut handler = handler(index, Stage::Data, scope, name);
        handler.required_services = names(tokens);
        handler
    }

    fn checked(
        handlers: &[Handler],
        action: Action,
        check: CheckMode,
        envs: &[&str],
        missing: &[&str],
    ) -> Result<Plan, ProvisionCommandError> {
        let mut asked = request(action);
        asked.stage = Some(Stage::Data);
        asked.service_check = check;
        plan_with(handlers, &asked, Shared::Run, "", envs, missing)
    }

    fn required(phase: &Phase) -> Vec<(&str, &str)> {
        phase
            .stages
            .iter()
            .flat_map(|stage| &stage.required)
            .map(|token| (token.scope.as_str(), token.service.as_str()))
            .collect()
    }

    #[test]
    fn a_stage_requires_each_service_of_its_acting_handlers_once() {
        let handlers = [
            requiring(0, HandlerScope::Environment, "", &["alpha/db"]),
            requiring(1, HandlerScope::Worktree, "", &["workspace/mq", "alpha/db"]),
        ];

        let plan =
            checked(&handlers, Action::Apply, CheckMode::Run, &["alpha"], &[]).expect("a plan");

        assert_eq!(
            required(&plan.phases[0]),
            [("alpha", "db"), ("workspace", "mq")]
        );
    }

    #[test]
    fn a_workspace_phase_accepts_a_workspace_service() {
        let handlers = [requiring(0, HandlerScope::Workspace, "", &["workspace/mq"])];

        let plan =
            checked(&handlers, Action::Apply, CheckMode::Run, &["alpha"], &[]).expect("a plan");

        assert_eq!(required(&plan.phases[0]), [("workspace", "mq")]);
    }

    #[test]
    fn a_step_that_runs_nothing_requires_nothing() {
        let handlers = [requiring(0, HandlerScope::Environment, "", &["db"])];

        let plan =
            checked(&handlers, Action::Destroy, CheckMode::Run, &["alpha"], &[]).expect("a plan");

        assert!(required(&plan.phases[0]).is_empty());
    }

    #[test]
    fn no_service_is_required_when_the_check_is_off() {
        let handlers = [requiring(0, HandlerScope::Environment, "", &["db"])];

        let plan = checked(
            &handlers,
            Action::Apply,
            CheckMode::Off,
            &["alpha"],
            &["gamma"],
        )
        .expect("a plan");

        assert!(required(&plan.phases[0]).is_empty());
        assert!(required(&plan.missing[0]).is_empty());
    }

    #[test]
    fn a_bypassed_check_lists_tokens_without_validating_them() {
        let handlers = [requiring(0, HandlerScope::Environment, "", &["db", "/db"])];

        let plan =
            checked(&handlers, Action::Apply, CheckMode::Bypass, &["alpha"], &[]).expect("a plan");

        assert_eq!(required(&plan.phases[0]), [("", "db")]);
    }

    #[test]
    fn the_tokens_of_a_missing_environment_are_listed_and_not_validated() {
        let handlers = [requiring(0, HandlerScope::Environment, "", &["alpha/db"])];

        let plan = checked(
            &handlers,
            Action::Apply,
            CheckMode::Run,
            &["alpha"],
            &["gamma"],
        )
        .expect("a plan");

        assert_eq!(required(&plan.missing[0]), [("alpha", "db")]);
    }

    #[test]
    fn a_token_is_shown_as_declared_with_or_without_a_scope() {
        for declared in ["alpha/db", "db", "alpha/", "alpha/db/replica"] {
            assert_eq!(token(declared).to_string(), declared);
        }
    }

    #[test]
    fn a_wrong_token_refuses_the_plan_naming_the_handler_and_the_token() {
        let other = |env: &str| TokenFault::OtherEnv {
            env: env.to_owned(),
        };
        let in_workspace = TokenFault::EnvInWorkspacePhase {
            env: "alpha".to_owned(),
        };
        for (scope, token, fault) in [
            (HandlerScope::Environment, "db", TokenFault::Shape),
            (HandlerScope::Environment, "alpha/", TokenFault::Shape),
            (HandlerScope::Environment, "/db", TokenFault::Shape),
            (HandlerScope::Environment, "beta/db", other("beta")),
            (HandlerScope::Workspace, "alpha/db", in_workspace),
        ] {
            let handlers = [requiring(0, scope, "seed", &["workspace/mq", token])];

            let refused = checked(&handlers, Action::Apply, CheckMode::Run, &["alpha"], &[]);

            assert_eq!(
                refused,
                Err(ProvisionCommandError::ServiceToken {
                    label: handlers[0].label(),
                    name: Some("seed".to_owned()),
                    token: token.to_owned(),
                    fault,
                })
            );
        }
    }

    #[test]
    fn of_two_wrong_tokens_the_one_of_the_earlier_phase_is_reported() {
        let handlers = [
            requiring(0, HandlerScope::Environment, "", &["db"]),
            requiring(1, HandlerScope::Workspace, "", &["alpha/db"]),
        ];

        let refused = checked(&handlers, Action::Apply, CheckMode::Run, &["alpha"], &[]);

        assert!(
            matches!(
                &refused,
                Err(ProvisionCommandError::ServiceToken { token, .. }) if token == "alpha/db"
            ),
            "{refused:?}"
        );
    }
}
