//! `destroy` of an environment that holds nested workspaces, against the host's git and a stand-in `winter`
//! that answers each status read: what refuses the teardown, what `force` does and does not bypass, what a dry
//! run previews, and what is run in a child.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use winter_workspace_core::{
    Action, Call, Diagnostics, Exit, Finished, InitEvent, Log, Options, OsFiles, OsPrograms,
    PinPorts, ProcessEnv, Program, RunEnd, RunPrograms, destroy, load_workspace,
};
use winter_workspace_test_support::{
    CommitSpec, Found, Git, TempTree, WorkspaceBuilder, snapshot_outside_git,
};

#[path = "support/spans.rs"]
mod spans;
use spans::Spans;

#[path = "support/programs.rs"]
mod programs;

const STATE: &str = "[env_index]\nalpha = 1\n";

/// The projects of the workspace; every one but `api` is nested.
const PROJECTS: [&str; 3] = ["api", "child", "other"];

struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

/// A workspace whose environment `alpha` holds a worktree of the plain project `api` and of the nested projects
/// `child` and `other`, with a stand-in `winter` whose status read of each holds nothing.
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
    let documents = tree.root().join("documents");
    fs::create_dir(&documents).expect("documents/");
    let script = format!(
        "#!/bin/sh\n\
         here=$(pwd -P)\n\
         printf '%s|%s\\n' \"$here\" \"$*\" >>'{calls}/winter'\n\
         cat '{documents}'/\"${{here##*/}}\"\n",
        calls = tree.root().join("calls").display(),
        documents = documents.display(),
    );
    tree.executable(&tree.root().join("bin/winter"), &script)
        .expect("a stand-in winter");
    let fixture = Fixture { tree, root };
    for name in ["child", "other"] {
        fixture.holds(name, json!([]), json!([]));
    }
    fixture
}

/// The arguments of every program call, in order, a `winter` call marked as one.
struct Recording(OsPrograms, Arc<Mutex<Vec<String>>>);

impl Recording {
    fn note(&self, call: &Call<'_>) {
        let args: Vec<_> = call
            .args
            .iter()
            .map(|&arg| OsStr::to_string_lossy(arg))
            .collect();
        let program = match call.program {
            Program::Winter => "winter ",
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

    fn stream(&self, call: &Call<'_>, line: &mut dyn FnMut(&[u8])) -> io::Result<Exit> {
        self.note(call);
        self.0.stream(call, line)
    }
}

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

    fn winter_calls(&self) -> Vec<&str> {
        self.calls
            .iter()
            .filter(|call| call.starts_with("winter "))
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
        let mut events = Vec::new();
        let end = destroy(
            &ports,
            &env,
            &mut diagnostics,
            &workspace,
            "alpha",
            Options { force, dry_run },
            &mut |event, _| {
                events.push(event.clone());
                Ok(())
            },
        );
        let RunEnd::Completed { success } = end else {
            panic!("{end:?}: {events:?}");
        };
        let calls = calls.lock().expect("the calls").clone();
        Ran {
            events,
            success,
            calls,
        }
    }

    /// Every file of the workspace outside git's own.
    fn files(&self) -> std::collections::BTreeMap<PathBuf, Found> {
        snapshot_outside_git(&self.root)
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
            "{}|ws status --json",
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
        assert_eq!(ran.winter_calls(), ["winter ws status --json"; 2]);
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
fn force_removes_an_environment_whose_children_hold_work_and_destroys_no_child_env() {
    for changes in [json!({"dirty": 1}), json!({"ahead": 1, "upstream": null})] {
        let f = fixture();
        f.holds("child", env(changes.clone()), json!([]));

        let preview = f.destroy(true, true);

        assert!(preview.success, "{changes}: {:?}", preview.events);
        assert_eq!(preview.errors(), []);

        let ran = f.destroy(true, false);

        assert!(ran.success, "{changes}: {:?}", ran.events);
        assert_eq!(ran.errors(), []);
        assert!(!f.root.join("alpha").exists(), "{changes}");
        assert_eq!(ran.winter_calls(), ["winter ws status --json"; 2]);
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
            "nested workspace state — winter in {} resolved workspace {}, not the nested workspace; \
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
        assert_eq!(ran.winter_calls(), ["winter ws status --json"; 2]);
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
        f.starts(),
        [f.status_start("child"), f.status_start("other")]
    );
    let position = |wanted: &str| ran.calls.iter().position(|call| call.starts_with(wanted));
    let last_read = ran
        .calls
        .iter()
        .rposition(|call| call == "winter ws status --json")
        .expect("a status read");
    let removal = position("worktree remove").expect("a removal");
    assert!(last_read < removal, "{:?}", ran.calls);
    assert_eq!(position("winter ws destroy"), None, "{:?}", ran.calls);
}

const BOUND: &str = "[capabilities]\nservice = \"tmux\"\n";

impl Fixture {
    fn child_root(&self, name: &str) -> PathBuf {
        self.root.join("alpha").join(name)
    }

    /// Writes `text` as the shared configuration of the nested project `name`, committed so that the worktree
    /// stays clean.
    fn configures(&self, name: &str, text: &str) {
        let root = self.child_root(name);
        fs::write(root.join(".winter/config.toml"), text).expect("the child configuration");
        Git::new(&self.tree)
            .expect("git")
            .run(&root, &["commit", "-qam", "configure"])
            .expect("a commit");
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
    f.configures("child", BOUND);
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
    assert_eq!(ran.winter_calls(), ["winter ws status --json"; 2]);
    assert_eq!(f.files(), before);
}

#[test]
fn a_dry_run_previews_every_child_env_before_any_service_stop() {
    let f = fixture();
    for name in ["child", "other"] {
        f.configures(name, BOUND);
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
fn a_child_configuration_that_is_not_toml_fails_the_preview_of_its_services() {
    let f = fixture();
    f.configures("other", BOUND);
    f.holds("child", env(json!({})), json!([]));
    // The audit reads the configuration of each child as it reads its status, so the file of `child` goes bad
    // at the status read of `other`, which comes after.
    let local = f.child_root("child").join(".winter/config.local.toml");
    let script = f.tree.root().join("bin/winter");
    let spoil = format!(
        "#!/bin/sh\n[ \"${{PWD##*/}}\" = other ] && printf 'not toml' >'{}'\n",
        local.display()
    );
    let stand_in = fs::read_to_string(&script).expect("the stand-in");
    let stand_in = stand_in.replacen("#!/bin/sh\n", &spoil, 1);
    fs::write(&script, stand_in).expect("the stand-in");

    let ran = f.destroy(true, true);

    assert!(!ran.success, "{:?}", ran.events);
    let errors = ran.errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].0, "child");
    let cause = errors[0]
        .1
        .strip_prefix("nested workspace services — ")
        .expect("the service preview's error");
    assert!(cause.contains(&local.display().to_string()), "{cause}");
    assert!(cause.contains("TOML"), "{cause}");
    // The child that can be read is still previewed, and so are the worktrees.
    let (events, ..) = previewed(&ran);
    assert_eq!(
        events,
        [
            f.nested_action("child", "beta", Action::WouldDestroyNestedEnv, "beta"),
            f.nested_action("other", "", Action::WouldStopNestedServices, ""),
        ]
    );
}
