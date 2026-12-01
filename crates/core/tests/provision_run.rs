//! The run of a provision plan, with real programs and files in an isolated tree.

use std::collections::BTreeMap;
use std::fs;

use winter_workspace_core::{
    CheckMode, Diagnostics, DispatchPorts, Executed, Interrupts, Log, NoTrace, OsFiles, OsPrograms,
    OsProviderHost, PinPorts, Precondition, ProcessEnv, ProvisionAction, ProvisionEvent,
    ProvisionStop, Request, Scopes, Shared, Status, build_plan, load_workspace, parse_handlers,
    run_provision,
};
use winter_workspace_test_support::TempTree;

#[test]
fn a_chain_runs_up_to_the_first_missing_project_worktree() {
    let tree = TempTree::new().expect("an isolated tree");
    let programs = OsPrograms::new(
        &ProcessEnv::from_vars(
            tree.env()
                .variables()
                .map(|(name, value)| (name.to_owned(), value.to_owned())),
        ),
        false,
    );
    let root = tree.workspace_dir();
    fs::create_dir_all(root.join(".winter")).expect(".winter/");
    fs::create_dir_all(root.join("alpha/web")).expect("a directory");
    let handler = |stage: &str, project: &str| {
        format!(
            "[[provision.{stage}]]\nscope = 'feature-environment'\nproject = '{project}'\n\
             apply = 'echo \"{project} $WINTER_ENV\"'\n"
        )
    };
    let projects: String = ["web", "api"]
        .iter()
        .map(|name| {
            format!(
                "[[project_repository]]\nname = '{name}'\n\
                 url = 'https://fixture.invalid/{name}.git'\n"
            )
        })
        .collect();
    fs::write(
        root.join(".winter/config.toml"),
        projects + &handler("dependency", "web") + &handler("resource", "api"),
    )
    .expect("the configuration");
    let workspace = load_workspace(&OsFiles, &root).expect("a workspace");
    let handlers = parse_handlers(
        &workspace.config.provision,
        &workspace.config.project_repositories,
    )
    .expect("handlers");
    let request = Request {
        patterns: Vec::new(),
        stage: None,
        action: ProvisionAction::Apply,
        seed: false,
        name: None,
        service_check: CheckMode::Off,
        dry_run: false,
    };
    let plan = build_plan(
        &handlers,
        &request,
        Shared::Run,
        None,
        &["alpha".to_owned()],
        &[],
    )
    .expect("a plan");
    let ports = PinPorts {
        files: &OsFiles,
        writer: &OsFiles,
        programs: &programs,
        tracer: &NoTrace,
    };
    let snapshot = ProcessEnv::from_vars([]);
    let interrupts = Interrupts::new();
    let dispatch = DispatchPorts {
        providers: &[],
        workspace: &workspace,
        snapshot: &snapshot,
        files: &OsFiles,
        host: &OsProviderHost::new(),
        programs: &programs,
        interrupts: &interrupts,
    };
    let mut sent = Vec::new();
    let mut err = Vec::new();

    let executed = run_provision(
        &ports,
        &mut Diagnostics {
            err: &mut err,
            log: Log::DEFAULT,
        },
        &workspace,
        &plan,
        &dispatch,
        &mut Scopes::new(BTreeMap::from([("alpha".to_owned(), 1)])),
        &mut |event, _| {
            sent.push(match event {
                ProvisionEvent::Started { .. } => "started".to_owned(),
                ProvisionEvent::SubtargetStarted { stage } => format!("stage {stage}"),
                ProvisionEvent::ExecutionStarted { .. } => "execution started".to_owned(),
                ProvisionEvent::ExecutionOutputLine { line, .. } => format!("line {line}"),
                ProvisionEvent::ExecutionCompleted { exit, .. } => format!("completed {exit}"),
                ProvisionEvent::HandlerResult(outcome) => format!("result {}", outcome.ok()),
                ProvisionEvent::Finished(outcome) => format!("finished {:?}", outcome.status),
                other => format!("{other:?}"),
            });
            Ok(())
        },
    );

    assert_eq!(
        sent,
        [
            "started",
            "stage dependency",
            "execution started",
            "line web alpha",
            "completed 0",
            "result true",
            "stage resource",
            "finished Error",
        ]
    );
    let Executed::Completed(outcomes) = executed else {
        panic!("not completed: {executed:?}");
    };
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, Status::Error);
    assert!(
        matches!(
            &outcomes[0].stop,
            Some(ProvisionStop::Precondition(Precondition::ProjectWorktreeMissing { path, .. }))
                if *path == root.join("alpha/api")
        ),
        "{outcomes:?}"
    );
}
