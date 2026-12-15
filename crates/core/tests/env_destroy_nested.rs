//! `destroy` of an environment that holds nested workspaces, against the host's git and a stand-in `winter-workspace`
//! that answers each status read and each retiring command: what refuses the teardown, what `force` does and
//! does not bypass, what a dry run previews, and what is run in a child.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use winter_workspace_core::{
    Action, Call, Diagnostics, Exit, Finished, InitEvent, Log, Options, OsFiles, OsPrograms,
    PinPorts, ProcessEnv, Program, RunEnd, RunPrograms, StreamError, Termination, load_workspace,
};
use winter_workspace_test_support::{
    CommitSpec, Found, TempTree, WorkspaceBuilder, snapshot_outside_git,
};

#[path = "support/spans.rs"]
mod spans;
use spans::Spans;

#[path = "support/programs.rs"]
mod programs;

#[path = "support/no_services.rs"]
mod no_services;
use no_services::destroy_without_services;

const STATE: &str = "[env_index]\nalpha = 1\n";
/// The exclude file of the workspace, holding the block of `alpha`.
const EXCLUDES: &str =
    "user-line\n\n# >>> winter-dir/alpha (managed by winter)\n/alpha/\n# <<< winter-dir/alpha\n";

/// The projects of the workspace; every one but `api` is nested.
const PROJECTS: [&str; 3] = ["api", "child", "other"];

struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

/// A workspace whose environment `alpha` holds a worktree of the plain project `api` and of the nested projects
/// `child` and `other`, with a stand-in `winter-workspace` whose status read of each holds nothing.
fn fixture() -> Fixture {
    let tree = TempTree::new().expect("an isolated tree");
    let mut config = String::new();
    let mut builder = WorkspaceBuilder::new(&tree)
        .state(STATE)
        .root_repository("");
    for name in PROJECTS {
        config.push_str(&format!(
            "[[project_repository]]\nname = '{name}'\nurl = 'https://fixture.invalid/{name}.git'\n"
        ));
        if name != "api" {
            config.push_str("nested = true\n");
        }
        let seed = CommitSpec {
            message: "seed".to_owned(),
            files: vec![(".winter/config.toml".to_owned(), Vec::new())],
            ..CommitSpec::default()
        };
        builder = builder
            .remote(name, vec![seed])
            .project(name)
            .env_worktree("alpha", name);
    }
    let root = builder.config(&config).build().expect("a workspace").root;
    fs::create_dir_all(root.join(".git/info")).expect("info/");
    fs::write(root.join(".git/info/exclude"), EXCLUDES).expect("the exclude file");
    let documents = tree.root().join("documents");
    fs::create_dir(&documents).expect("documents/");
    let exits = tree.root().join("exits");
    fs::create_dir(&exits).expect("exits/");
    let script = format!(
        "#!/bin/sh\n\
         here=$(pwd -P)\n\
         printf '%s|%s\\n' \"$here\" \"$*\" >>'{calls}/winter'\n\
         if test \"$*\" = 'status --json'; then exec cat '{documents}'/\"${{here##*/}}\"; fi\n\
         echo \"ran $*\"\n\
         code='{exits}'/\"${{here##*/}} $1 $2 $3\"\n\
         if test -f \"$code\"; then exit \"$(cat \"$code\")\"; fi\n",
        calls = tree.root().join("calls").display(),
        documents = documents.display(),
        exits = exits.display(),
    );
    tree.executable(&tree.root().join("bin/winter-workspace"), &script)
        .expect("a stand-in winter-workspace");
    let fixture = Fixture { tree, root };
    for name in ["child", "other"] {
        fixture.holds(name, json!([]), json!([]));
    }
    fixture
}

/// The arguments of every program call, in order, a `winter-workspace` call marked as one, and the return of each
/// streamed `winter-workspace` call.
struct Recording(OsPrograms, Arc<Mutex<Vec<String>>>);

impl Recording {
    fn note(&self, call: &Call<'_>) {
        let args: Vec<_> = call
            .args
            .iter()
            .map(|&arg| OsStr::to_string_lossy(arg))
            .collect();
        let program = match call.program {
            Program::Workspace => "winter-workspace ",
            _ => "",
        };
        let line = format!("{program}{}", args.join(" "));
        self.1.lock().expect("the calls").push(line);
    }
}

impl RunPrograms for Recording {
    fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
        self.note(call);
        self.0.run(call)
    }

    fn stream(&self, call: &Call<'_>, line: &mut dyn FnMut(&[u8])) -> Result<Exit, StreamError> {
        self.note(call);
        let exit = self.0.stream(call, line);
        if matches!(call.program, Program::Workspace) {
            self.1.lock().expect("the calls").push(RETURNED.to_owned());
        }
        exit
    }
}

/// The entry of [`Recording`] for a `winter-workspace` call that has ended.
const RETURNED: &str = "returned";

struct Ran {
    events: Vec<InitEvent>,
    success: bool,
    /// Every program call the teardown made.
    calls: Vec<String>,
}

impl Ran {
    fn errors(&self) -> Vec<(&str, &str)> {
        self.events
            .iter()
            .filter_map(|event| match event {
                InitEvent::RepoError { repo, error } => Some((repo.as_str(), error.as_str())),
                _ => None,
            })
            .collect()
    }

    fn workspace_calls(&self) -> Vec<&str> {
        self.calls
            .iter()
            .filter(|call| call.starts_with("winter-workspace "))
            .map(String::as_str)
            .collect()
    }
}

impl Fixture {
    /// Sets what the status read of the nested project `name` reports.
    fn holds(&self, name: &str, environments: Value, projects: Value) {
        let root = self.root.join("alpha").join(name);
        self.writes(name, &root, environments, projects);
    }

    fn writes(&self, name: &str, root: &std::path::Path, environments: Value, projects: Value) {
        let document = json!({
            "schema_version": 1,
            "workspace": {"root_path": root},
            "environments": environments,
            "projects": projects,
            "standalones": [],
        });
        let path = self.tree.root().join("documents").join(name);
        fs::write(path, document.to_string()).expect("the document");
    }

    fn destroy(&self, force: bool, dry_run: bool) -> Ran {
        let mut events = Vec::new();
        let (end, calls) = self.destroy_into(force, dry_run, &mut |event| {
            events.push(event.clone());
            Ok(())
        });
        let RunEnd::Completed { success } = end else {
            panic!("{end:?}: {events:?}");
        };
        Ran {
            events,
            success,
            calls,
        }
    }

    /// The ending of a teardown whose events go to `sink`, with every program call it made.
    fn destroy_into(
        &self,
        force: bool,
        dry_run: bool,
        sink: &mut dyn FnMut(&InitEvent) -> Result<(), Termination>,
    ) -> (RunEnd, Vec<String>) {
        let options = Options {
            force,
            dry_run,
            strict: false,
            provision_teardown: true,
        };
        self.destroy_with(options, sink)
    }

    /// [`destroy_into`](Self::destroy_into) under `options`.
    fn destroy_with(
        &self,
        options: Options,
        sink: &mut dyn FnMut(&InitEvent) -> Result<(), Termination>,
    ) -> (RunEnd, Vec<String>) {
        let env = ProcessEnv::from_vars(
            self.tree
                .env()
                .variables()
                .map(|(name, value)| (name.to_owned(), value.to_owned())),
        );
        let calls = Arc::new(Mutex::new(Vec::new()));
        let programs = Recording(programs::pinned(&self.tree), Arc::clone(&calls));
        let workspace = load_workspace(&OsFiles, &self.root).expect("a configuration");
        let spans = Spans::default();
        let ports = PinPorts {
            files: &OsFiles,
            writer: &OsFiles,
            programs: &programs,
            tracer: &spans,
        };
        let mut stderr = Vec::new();
        let mut diagnostics = Diagnostics {
            err: &mut stderr,
            log: Log::DEFAULT,
        };
        let end = destroy_without_services(
            &ports,
            &env,
            &mut diagnostics,
            &workspace,
            "alpha",
            options,
            &mut |event, _| sink(event),
        );
        let calls = calls.lock().expect("the calls").clone();
        (end, calls)
    }

    /// Gives the nested project `name` a service provider, in a provider configuration git ignores.
    fn binds_service(&self, name: &str) {
        let exclude = self
            .root
            .join("projects")
            .join(name)
            .join(".git/info/exclude");
        fs::create_dir_all(exclude.parent().expect("info/")).expect("info/");
        fs::write(exclude, "/.winter/config/\n").expect("the exclude file");
        let provider = self.child_root(name).join(".winter/config/service-tmux");
        fs::create_dir_all(&provider).expect("the provider directory");
        fs::write(provider.join("config.toml"), "").expect("the provider configuration");
    }

    /// Makes the stand-in exit 1 from the command `command` in the nested project `name`.
    fn fails(&self, name: &str, command: &str) {
        let path = self
            .tree
            .root()
            .join("exits")
            .join(format!("{name} {command}"));
        fs::write(path, "1").expect("the exit code");
    }

    /// The stand-in's starts other than status reads, each as `<project>|<arguments>`.
    fn retiring_starts(&self) -> Vec<String> {
        let alpha = format!("{}/", self.root.join("alpha").display());
        self.starts()
            .iter()
            .filter(|start| !start.ends_with("|status --json"))
            .map(|start| start.replacen(&alpha, "", 1))
            .collect()
    }

    /// Every file of the workspace outside git's own.
    fn files(&self) -> std::collections::BTreeMap<PathBuf, Found> {
        snapshot_outside_git(&self.root)
    }

    fn exclude(&self) -> String {
        fs::read_to_string(self.root.join(".git/info/exclude")).expect("the exclude file")
    }

    /// The working directory and arguments of each start of the stand-in.
    fn starts(&self) -> Vec<String> {
        fs::read_to_string(self.tree.root().join("calls/winter"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn status_start(&self, name: &str) -> String {
        format!(
            "{}|status --json",
            self.root.join("alpha").join(name).display()
        )
    }

    /// Asserts that `ran` failed with `errors`, previewed nothing in the children, removed nothing, and ran only
    /// status reads in them.
    fn assert_refused(
        &self,
        ran: &Ran,
        before: &std::collections::BTreeMap<PathBuf, Found>,
        errors: &[(&str, &str)],
    ) {
        assert!(!ran.success, "{:?}", ran.events);
        assert_eq!(ran.errors(), errors);
        assert!(
            !ran.events.iter().any(is_nested_preview),
            "{:?}",
            ran.events
        );
        assert_eq!(&self.files(), before);
        assert!(
            !ran.calls
                .iter()
                .any(|call| call.starts_with("worktree remove")),
            "{:?}",
            ran.calls
        );
        assert_eq!(ran.workspace_calls(), ["winter-workspace status --json"; 2]);
    }
}

/// A clean worktree row of a child environment, with each member of `changes` set in it.
fn row(changes: Value) -> Value {
    let mut row = json!({
        "repo": "lib", "dirty": 0, "ahead": 0, "tracking_ahead": 0,
        "upstream": "origin/beta", "tracking_ref_present": true,
    });
    for (name, value) in changes.as_object().expect("an object of changes") {
        row[name] = value.clone();
    }
    row
}

fn env(changes: Value) -> Value {
    json!([{"name": "beta", "worktrees": [row(changes)]}])
}

const DIRTY: &str =
    "refusing to destroy — dirty worktrees: child (nested: beta). Re-run with --force to bypass.";

fn unpushed(entry: &str) -> String {
    format!(
        "refusing to destroy — unpushed work in nested workspaces: {entry}. It would be deleted with the \
         worktree; to keep it, commit and push it or move it out of the worktree first, or re-run with --force \
         to delete it."
    )
}

#[test]
fn a_dirty_env_of_a_child_refuses_the_teardown_and_its_preview() {
    let f = fixture();
    f.holds("child", env(json!({"dirty": 1})), json!([]));
    let before = f.files();

    for dry_run in [false, true] {
        let ran = f.destroy(false, dry_run);

        f.assert_refused(&ran, &before, &[("alpha", DIRTY)]);
    }
}

#[test]
fn an_unpushed_branch_of_a_child_refuses_the_teardown_and_its_preview() {
    let f = fixture();
    f.holds(
        "child",
        env(json!({"ahead": 1, "upstream": null})),
        json!([]),
    );
    let before = f.files();
    let refusal = unpushed("child (nested: beta/lib (unpushed branch))");

    for dry_run in [false, true] {
        let ran = f.destroy(false, dry_run);

        f.assert_refused(&ran, &before, &[("alpha", &refusal)]);
    }
}

#[test]
fn a_child_that_leaves_out_its_stash_count_refuses_as_unpushed() {
    let f = fixture();
    let checkout = json!([{"repo": "lib", "dirty": 0, "ahead_origin": 0, "local_only_commits": 0}]);
    f.holds("child", json!([]), checkout);
    let before = f.files();

    let ran = f.destroy(false, false);

    let refusal = unpushed("child (nested: projects/lib (stashes unknown))");
    f.assert_refused(&ran, &before, &[("alpha", &refusal)]);
}

#[test]
fn the_work_of_the_environment_and_of_its_children_are_refused_together() {
    let f = fixture();
    fs::write(f.root.join("alpha/api/untracked"), "work\n").expect("a change");
    f.holds("child", env(json!({"dirty": 1})), json!([]));
    f.holds("other", env(json!({"tracking_ahead": 1})), json!([]));
    let before = f.files();

    let ran = f.destroy(false, false);

    let dirty = "refusing to destroy — dirty worktrees: api, child (nested: beta). Re-run with --force to \
                 bypass.";
    let refusal = unpushed("other (nested: beta/lib (unpushed commits))");
    f.assert_refused(&ran, &before, &[("alpha", dirty), ("alpha", &refusal)]);
}

#[test]
fn force_destroys_the_child_envs_that_hold_work_and_its_preview_destroys_none() {
    for changes in [json!({"dirty": 1}), json!({"ahead": 1, "upstream": null})] {
        let f = fixture();
        f.holds("child", env(changes.clone()), json!([]));

        let preview = f.destroy(true, true);

        assert!(preview.success, "{changes}: {:?}", preview.events);
        assert_eq!(preview.errors(), []);
        assert_eq!(
            preview.workspace_calls(),
            ["winter-workspace status --json"; 2]
        );

        let ran = f.destroy(true, false);

        assert!(ran.success, "{changes}: {:?}", ran.events);
        assert_eq!(ran.errors(), []);
        assert!(!f.root.join("alpha").exists(), "{changes}");
        assert_eq!(f.retiring_starts(), ["child|env destroy beta --force"]);
    }
}

#[test]
fn a_child_that_reports_another_root_keeps_the_environment_even_under_force() {
    let f = fixture();
    let elsewhere = f.root.join("alpha/api");
    f.writes("child", &elsewhere, json!([]), json!([]));
    let before = f.files();

    for dry_run in [false, true] {
        let ran = f.destroy(true, dry_run);

        assert!(!ran.success, "{:?}", ran.events);
        let errors = ran.errors();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert_eq!(errors[0].0, "child");
        let mismatch = format!(
            "nested workspace state — winter-workspace in {} resolved workspace {}, not the nested workspace; \
             refusing to run it",
            f.root.join("alpha/child").display(),
            elsewhere.display(),
        );
        assert!(errors[0].1.starts_with(&mismatch), "{errors:?}");
        assert_eq!(
            errors[1],
            (
                "alpha",
                "refusing to destroy — cannot read nested workspace: child; keeping the env."
            )
        );
        assert_eq!(f.files(), before);
        assert!(
            !ran.calls
                .iter()
                .any(|call| call.starts_with("worktree remove")),
            "{:?}",
            ran.calls
        );
        assert_eq!(ran.workspace_calls(), ["winter-workspace status --json"; 2]);
    }
}

#[test]
fn an_unreadable_first_child_leaves_the_second_read_and_is_named_alone() {
    let f = fixture();
    fs::write(f.tree.root().join("documents/child"), "no document").expect("the document");
    f.holds("other", env(json!({"dirty": 1})), json!([]));

    let ran = f.destroy(false, false);

    assert!(!ran.success, "{:?}", ran.events);
    assert_eq!(
        f.starts(),
        [f.status_start("child"), f.status_start("other")]
    );
    let errors = ran.errors();
    let repos: Vec<_> = errors.iter().map(|&(repo, _)| repo).collect();
    assert_eq!(repos, ["child", "alpha"], "{errors:?}");
    assert_eq!(
        errors[1].1,
        "refusing to destroy — cannot read nested workspace: child; keeping the env."
    );
    assert!(f.root.join("alpha/api").is_dir());
}

#[test]
fn every_child_is_read_before_anything_is_destroyed_or_removed() {
    let f = fixture();
    for name in ["child", "other"] {
        f.holds(name, env(json!({})), json!([]));
    }

    let ran = f.destroy(false, false);

    assert!(ran.success, "{:?}", ran.events);
    assert_eq!(
        f.starts()[..2],
        [f.status_start("child"), f.status_start("other")]
    );
    assert_eq!(
        f.retiring_starts(),
        ["child|env destroy beta", "other|env destroy beta"]
    );
    let position = |wanted: &str| ran.calls.iter().position(|call| call.starts_with(wanted));
    let last_read = ran
        .calls
        .iter()
        .rposition(|call| call == "winter-workspace status --json")
        .expect("a status read");
    let removal = position("worktree remove").expect("a removal");
    let first_destroy = position("winter-workspace env destroy").expect("a child destroy");
    assert!(last_read < first_destroy, "{:?}", ran.calls);
    assert!(first_destroy < removal, "{:?}", ran.calls);
}

/// The status of a child that holds the clean environments `a` and `b`.
fn clean_envs_a_and_b() -> Value {
    json!([
        {"name": "a", "worktrees": [row(json!({}))]},
        {"name": "b", "worktrees": [row(json!({}))]},
    ])
}

#[test]
fn each_child_env_is_destroyed_and_the_services_stopped_before_anything_is_removed() {
    let f = fixture();
    f.holds("child", clean_envs_a_and_b(), json!([]));
    f.binds_service("child");

    let ran = f.destroy(false, false);

    assert!(ran.success, "{:?}", ran.events);
    assert_eq!(ran.errors(), []);
    assert_eq!(
        f.retiring_starts(),
        [
            "child|env destroy a",
            "child|env destroy b",
            "child|service down workspace",
        ]
    );
    let root = f.root.join("alpha/child");
    let commands = [
        ("winter-workspace env destroy a", "env destroy a"),
        ("winter-workspace env destroy b", "env destroy b"),
        (
            "winter-workspace service down workspace",
            "service down workspace",
        ),
    ];
    let mut expected = Vec::new();
    for (command, args) in commands {
        let repo = "child".to_owned();
        expected.push(InitEvent::CmdStarted {
            repo: repo.clone(),
            command: command.to_owned(),
        });
        expected.push(InitEvent::CmdOutputLine {
            repo: repo.clone(),
            line: format!("ran {args}"),
        });
        expected.push(InitEvent::CmdCompleted {
            repo: repo.clone(),
            command: command.to_owned(),
            returncode: 0,
        });
        let (location, action, detail) = match args.strip_prefix("env destroy ") {
            Some(env) => (root.join(env), Action::NestedEnvDestroyed, env),
            None => (root.clone(), Action::NestedServicesStopped, ""),
        };
        expected.push(InitEvent::RepoAction {
            repo,
            location: location.display().to_string(),
            action,
            detail: detail.to_owned(),
        });
    }
    assert_eq!(ran.events[1..=expected.len()], expected);
    assert!(!f.root.join("alpha").exists());
    let returns = ran.calls.iter().filter(|call| *call == RETURNED).count();
    assert_eq!(returns, 3, "{:?}", ran.calls);
    let last_return = ran.calls.iter().rposition(|call| call == RETURNED);
    let removal = ran
        .calls
        .iter()
        .position(|call| call.starts_with("worktree remove"));
    assert!(last_return < removal, "{:?}", ran.calls);
}

/// Asserts that `ran` failed with `errors`, and that every worktree, file, the exclude block, and the index
/// stay.
fn assert_kept(
    f: &Fixture,
    ran: &Ran,
    before: &std::collections::BTreeMap<PathBuf, Found>,
    errors: &[(&str, &str)],
) {
    assert!(!ran.success, "{:?}", ran.events);
    assert_eq!(ran.errors(), errors);
    assert_eq!(&f.files(), before);
    // The snapshot leaves out git's own files; the index is in the state file, which it holds.
    assert_eq!(f.exclude(), EXCLUDES);
    assert!(
        !ran.calls
            .iter()
            .any(|call| call.starts_with("worktree remove")),
        "{:?}",
        ran.calls
    );
}

#[test]
fn a_child_env_that_cannot_be_destroyed_keeps_the_environment_even_under_force() {
    let f = fixture();
    f.holds("child", clean_envs_a_and_b(), json!([]));
    f.binds_service("child");
    f.fails("child", "env destroy a");
    let before = f.files();

    let ran = f.destroy(true, false);

    assert_kept(
        &f,
        &ran,
        &before,
        &[
            (
                "child",
                "nested `winter-workspace env destroy a` exited with code 1",
            ),
            (
                "alpha",
                "aborting destroy — a nested env could not be destroyed; keeping the env.",
            ),
        ],
    );
    assert_eq!(
        f.retiring_starts(),
        ["child|env destroy a --force", "child|env destroy b --force"]
    );
}

#[test]
fn the_strict_and_the_provision_teardown_choices_are_forwarded_to_each_child_destroy() {
    for (strict, provision_teardown, flags) in [
        (false, true, ""),
        (true, true, " --strict"),
        (false, false, " --no-provision-teardown"),
        (true, false, " --strict --no-provision-teardown"),
    ] {
        let f = fixture();
        f.holds("child", clean_envs_a_and_b(), json!([]));
        f.binds_service("child");
        let options = Options {
            force: false,
            dry_run: false,
            strict,
            provision_teardown,
        };

        let (end, _) = f.destroy_with(options, &mut |_| Ok(()));

        assert!(
            matches!(end, RunEnd::Completed { success: true }),
            "{end:?}"
        );
        assert_eq!(
            f.retiring_starts(),
            [
                format!("child|env destroy a{flags}"),
                format!("child|env destroy b{flags}"),
                "child|service down workspace".to_owned(),
            ],
            "{flags:?}"
        );
    }
}

#[test]
fn services_that_cannot_be_stopped_keep_the_environment_even_under_force() {
    let f = fixture();
    for name in ["child", "other"] {
        f.binds_service(name);
    }
    f.fails("child", "service down workspace");
    let before = f.files();

    let ran = f.destroy(true, false);

    assert_kept(
        &f,
        &ran,
        &before,
        &[
            (
                "child",
                "nested `winter-workspace service down workspace` exited with code 1",
            ),
            (
                "alpha",
                "aborting destroy — a nested workspace's services could not be stopped; keeping the env.",
            ),
        ],
    );
    assert_eq!(
        f.retiring_starts(),
        [
            "child|service down workspace",
            "other|service down workspace"
        ]
    );
}

#[test]
fn a_child_that_binds_no_service_has_none_stopped() {
    let f = fixture();
    f.holds("child", clean_envs_a_and_b(), json!([]));

    let ran = f.destroy(false, false);

    assert!(ran.success, "{:?}", ran.events);
    assert_eq!(
        f.retiring_starts(),
        ["child|env destroy a", "child|env destroy b"]
    );
    assert!(!f.root.join("alpha").exists());
}

#[test]
fn a_sink_that_fails_during_a_phase_stops_the_run_before_the_next_one() {
    let f = fixture();
    f.holds("child", clean_envs_a_and_b(), json!([]));
    f.binds_service("child");
    let before = f.files();
    let mut after = Vec::new();
    let mut failed = false;

    let (end, calls) = f.destroy_into(false, false, &mut |event| {
        if failed {
            after.push(event.clone());
        }
        if matches!(event, InitEvent::CmdStarted { .. }) {
            failed = true;
            return Err(Termination::BrokenPipe);
        }
        Ok(())
    });

    assert!(
        matches!(end, RunEnd::Stopped(Termination::BrokenPipe)),
        "{end:?}"
    );
    assert_eq!(after, []);
    assert_eq!(
        f.retiring_starts(),
        ["child|env destroy a", "child|env destroy b"]
    );
    assert_eq!(f.files(), before);
    assert_eq!(f.exclude(), EXCLUDES);
    assert!(
        !calls.iter().any(|call| call.starts_with("worktree remove")),
        "{calls:?}"
    );
}

impl Fixture {
    fn child_root(&self, name: &str) -> PathBuf {
        self.root.join("alpha").join(name)
    }

    /// The event of `action` on the nested project `name` at `location` below its root.
    fn nested_action(&self, name: &str, location: &str, action: Action, detail: &str) -> InitEvent {
        let mut path = self.child_root(name);
        if !location.is_empty() {
            path.push(location);
        }
        InitEvent::RepoAction {
            repo: name.to_owned(),
            location: path.display().to_string(),
            action,
            detail: detail.to_owned(),
        }
    }
}

/// Whether `event` previews what the teardown would do in a nested workspace.
fn is_nested_preview(event: &InitEvent) -> bool {
    matches!(
        event,
        InitEvent::RepoAction {
            action: Action::WouldDestroyNestedEnv | Action::WouldStopNestedServices,
            ..
        }
    )
}

/// The nested events of `ran`, and where the first removal of a worktree is previewed among all of them.
fn previewed(ran: &Ran) -> (Vec<InitEvent>, usize, usize) {
    let last_nested = ran
        .events
        .iter()
        .rposition(is_nested_preview)
        .expect("a nested event");
    let first_worktree = ran
        .events
        .iter()
        .position(|event| {
            matches!(
                event,
                InitEvent::RepoAction {
                    action: Action::WouldRemoveWorktree,
                    ..
                }
            )
        })
        .expect("a previewed removal");
    let events = ran.events.iter().filter(|event| is_nested_preview(event));
    (events.cloned().collect(), last_nested, first_worktree)
}

fn two_envs() -> Value {
    json!([{"name": "beta", "worktrees": []}, {"name": "gamma", "worktrees": []}])
}

#[test]
fn a_dry_run_previews_each_child_env_then_the_service_stop_before_the_worktrees() {
    let f = fixture();
    f.binds_service("child");
    f.holds("child", two_envs(), json!([]));
    let before = f.files();

    let ran = f.destroy(false, true);

    assert!(ran.success, "{:?}", ran.events);
    let (events, last_nested, first_worktree) = previewed(&ran);
    assert_eq!(
        events,
        [
            f.nested_action("child", "beta", Action::WouldDestroyNestedEnv, "beta"),
            f.nested_action("child", "gamma", Action::WouldDestroyNestedEnv, "gamma"),
            f.nested_action("child", "", Action::WouldStopNestedServices, ""),
        ]
    );
    assert!(last_nested < first_worktree, "{:?}", ran.events);
    assert_eq!(
        f.starts(),
        [f.status_start("child"), f.status_start("other")]
    );
    assert_eq!(ran.workspace_calls(), ["winter-workspace status --json"; 2]);
    assert_eq!(f.files(), before);
}

#[test]
fn a_dry_run_previews_every_child_env_before_any_service_stop() {
    let f = fixture();
    for name in ["child", "other"] {
        f.binds_service(name);
        f.holds(name, env(json!({})), json!([]));
    }

    let ran = f.destroy(false, true);

    assert!(ran.success, "{:?}", ran.events);
    assert_eq!(
        previewed(&ran).0,
        [
            f.nested_action("child", "beta", Action::WouldDestroyNestedEnv, "beta"),
            f.nested_action("other", "beta", Action::WouldDestroyNestedEnv, "beta"),
            f.nested_action("child", "", Action::WouldStopNestedServices, ""),
            f.nested_action("other", "", Action::WouldStopNestedServices, ""),
        ]
    );
}

#[test]
fn a_child_that_binds_no_service_previews_no_service_stop() {
    let f = fixture();
    f.holds("child", env(json!({})), json!([]));

    let ran = f.destroy(false, true);

    assert!(ran.success, "{:?}", ran.events);
    assert_eq!(ran.errors(), []);
    assert_eq!(
        previewed(&ran).0,
        [f.nested_action("child", "beta", Action::WouldDestroyNestedEnv, "beta")]
    );
}

#[test]
fn a_provider_configuration_that_cannot_be_looked_at_fails_the_preview_and_keeps_the_environment() {
    let f = fixture();
    f.binds_service("child");
    let provider = f
        .child_root("child")
        .join(".winter/config/service-tmux/config.toml");
    fs::remove_file(&provider).expect("the provider configuration");
    std::os::unix::fs::symlink("config.toml", &provider).expect("a link to itself");
    let before = f.files();

    for dry_run in [true, false] {
        let ran = f.destroy(true, dry_run);

        assert!(!ran.success, "{:?}", ran.events);
        let errors = ran.errors();
        assert_eq!(errors[0].0, "child", "{errors:?}");
        assert!(
            errors[0].1.starts_with("nested workspace services — "),
            "{errors:?}"
        );
        assert!(
            errors[0].1.contains(&provider.display().to_string()),
            "{errors:?}"
        );
        assert_eq!(ran.workspace_calls(), ["winter-workspace status --json"; 2]);
        assert_eq!(f.files(), before);
    }
}

#[test]
fn a_child_configuration_that_is_not_toml_does_not_fail_the_preview_of_its_services() {
    let f = fixture();
    for name in ["child", "other"] {
        f.binds_service(name);
    }
    f.holds("child", env(json!({})), json!([]));
    // The audit reads the configuration of each child as it reads its status, so the file of `child` goes bad
    // at the status read of `other`, which comes after.
    let local = f.child_root("child").join(".winter/config.local.toml");
    let script = f.tree.root().join("bin/winter-workspace");
    let spoil = format!(
        "#!/bin/sh\n[ \"${{PWD##*/}}\" = other ] && printf 'not toml' >'{}'\n",
        local.display()
    );
    let stand_in = fs::read_to_string(&script).expect("the stand-in");
    let stand_in = stand_in.replacen("#!/bin/sh\n", &spoil, 1);
    fs::write(&script, stand_in).expect("the stand-in");

    let ran = f.destroy(true, true);

    assert!(ran.success, "{:?}", ran.events);
    assert_eq!(ran.errors(), []);
    assert_eq!(
        fs::read_to_string(&local).expect("the spoiled file"),
        "not toml"
    );
    assert_eq!(
        previewed(&ran).0,
        [
            f.nested_action("child", "beta", Action::WouldDestroyNestedEnv, "beta"),
            f.nested_action("child", "", Action::WouldStopNestedServices, ""),
            f.nested_action("other", "", Action::WouldStopNestedServices, ""),
        ]
    );
}
