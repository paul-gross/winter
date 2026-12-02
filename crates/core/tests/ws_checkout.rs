//! `ws checkout`: a feature branch adopted into the worktrees of one environment of a fixture workspace through
//! the host's git, asserting the rows, where each worktree is and what it tracks, and the git calls made.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use serde_json::{Value, json};
use winter_workspace_core::{
    CommandError, EnvNameError, HistoryError, RefTokenError, SelectionError, Termination,
};
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;
#[path = "support/stand_in_git.rs"]
mod stand_in_git;

use in_process::{Ended, InProcess};

const CONFIG: &str = "main_branch = \"main\"\nenv_aliases = [\"alpha\", \"beta\"]\n\n\
    [[project_repository]]\nname = \"api\"\n\n\
    [[project_repository]]\nname = \"web\"\n\n\
    [[project_repository]]\nname = \"lib\"\n\n\
    [[project_repository]]\nname = \"docs\"\npinned = true\n";

/// The projects of [`CONFIG`], in its order.
const PROJECTS: [&str; 4] = ["api", "web", "lib", "docs"];

/// The projects of [`CONFIG`] that are not pinned, in its order.
const TARGETS: [&str; 3] = ["api", "web", "lib"];

/// A workspace of the projects of a configuration, each with a worktree in `alpha` and `beta` that is on the
/// branch of its environment, at `origin/main`, and tracks nothing.
struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

/// Where a worktree is and what its environment's branch tracks.
#[derive(Debug, PartialEq, Eq)]
struct State {
    head: String,
    /// The branch `HEAD` is on, `None` when it is detached.
    on: Option<String>,
    /// The commit of the branch named as the environment.
    branch: String,
    /// The remote and the merge ref of that branch.
    tracking: [Option<String>; 2],
}

impl Fixture {
    fn new() -> Self {
        Self::configured(CONFIG, &PROJECTS)
    }

    fn configured(config: &str, projects: &[&str]) -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        // Fetch can detach automatic maintenance, which would outlive fixture setup and change a snapshot.
        let gitconfig = tree.root().join("gitconfig");
        let mut config_text = fs::read_to_string(&gitconfig).expect("git configuration");
        config_text.push_str("\n[maintenance]\n\tauto = false\n");
        fs::write(gitconfig, config_text).expect("git configuration");
        let mut builder = WorkspaceBuilder::new(&tree).config(config);
        for project in projects {
            builder = builder.seeded_project(project, &["alpha", "beta"]);
        }
        let root = builder.build().expect("a workspace").root;
        Self { tree, root }
    }

    fn git_support(&self) -> Git<'_> {
        Git::new(&self.tree).expect("git")
    }

    fn git(&self, repository: &str, args: &[&str]) -> String {
        self.git_support()
            .run(&self.root.join(repository), args)
            .expect("git output")
            .trim()
            .to_owned()
    }

    fn rev(&self, repository: &str, rev: &str) -> String {
        self.git(repository, &["rev-parse", rev])
    }

    fn setting(&self, repository: &str, key: &str) -> Option<String> {
        self.git_support()
            .setting(&self.root.join(repository), key)
            .expect("a setting")
    }

    fn state(&self, worktree: &str) -> State {
        let env = worktree.split('/').next().expect("an env");
        let on = self.git(worktree, &["branch", "--show-current"]);
        State {
            head: self.rev(worktree, "HEAD"),
            on: (!on.is_empty()).then_some(on),
            branch: self.rev(worktree, &format!("refs/heads/{env}")),
            tracking: ["remote", "merge"]
                .map(|name| self.setting(worktree, &format!("branch.{env}.{name}"))),
        }
    }

    /// The state of the worktree of every project of [`CONFIG`] in `env`.
    fn states(&self, env: &str) -> Vec<State> {
        PROJECTS
            .iter()
            .map(|project| self.state(&format!("{env}/{project}")))
            .collect()
    }

    /// Adds a commit that holds `files` on `branch` of the remote of `project`, fetches it into the source
    /// checkout, and answers its id.
    fn publish(&self, project: &str, branch: &str, files: &[&str]) -> String {
        let spec = CommitSpec {
            message: format!("{branch} of {project}"),
            files: files
                .iter()
                .map(|file| ((*file).to_owned(), format!("{branch}\n").into_bytes()))
                .collect(),
            branch: Some(branch.to_owned()),
            ..CommitSpec::default()
        };
        let id = self
            .git_support()
            .push_to_remote(project, &spec)
            .expect("a pushed commit");
        self.git(
            &format!("projects/{project}"),
            &["fetch", "--quiet", "origin"],
        );
        id
    }

    /// Publishes `feat/x`, which adds `added.txt`, in each of `projects`, and answers the commits in order.
    fn feature(&self, projects: &[&str]) -> Vec<String> {
        projects
            .iter()
            .map(|project| self.publish(project, "feat/x", &["added.txt"]))
            .collect()
    }

    /// Makes a commit of the new file `file` on what `worktree` has checked out.
    fn commit_in(&self, worktree: &str, file: &str) -> String {
        let spec = CommitSpec {
            message: file.to_owned(),
            files: vec![(file.to_owned(), b"local\n".to_vec())],
            ..CommitSpec::default()
        };
        self.git_support()
            .commit(&self.root.join(worktree), &spec)
            .expect("a commit")
    }

    fn write(&self, relative: &str, content: &str) {
        let path = self.root.join(relative);
        fs::create_dir_all(path.parent().expect("a parent")).expect("the directories");
        fs::write(path, content).expect("a file");
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.root.join(relative)).expect("a file")
    }

    /// Holds the lock of the configuration every worktree of `project` writes.
    fn lock_config(&self, project: &str) {
        self.write(&format!("projects/{project}/.git/config.lock"), "");
    }

    fn record_git(&self) {
        stand_in_git::record(&self.tree, "");
    }

    /// The calls noted so far, each as the directory below the root and the arguments.
    fn calls(&self) -> Vec<(String, String)> {
        stand_in_git::calls(&self.tree, &self.root)
    }

    fn checkout(&self, args: &[&str]) -> Ended {
        InProcess::new(&[&["ws", "checkout"], args].concat())
            .cwd(&self.root)
            .pinned(&self.tree.env())
            .run()
    }

    /// The document of a `--json` run with `args` that exits 1 with its result written.
    #[track_caller]
    fn reported(&self, args: &[&str]) -> Value {
        let ended = self.checkout(&[args, &["--json"]].concat());
        ended.assert_reported("ws checkout");
        assert_eq!(ended.stderr, "");
        serde_json::from_str(&ended.stdout).expect("a document")
    }

    /// The document of a `--json` run with `args` that succeeds.
    #[track_caller]
    fn adopted(&self, args: &[&str]) -> Value {
        self.checkout(&[args, &["--json"]].concat())
            .document("ws checkout")
    }
}

/// What a connected branch reads as its remote and its merge ref.
fn tracking(branch: &str) -> [Option<String>; 2] {
    ["origin".to_owned(), format!("refs/heads/{branch}")].map(Some)
}

const NOTHING: [Option<String>; 2] = [None, None];

/// The row of a repository that was moved from `previous`, where both `HEAD` and its branch were.
fn moved(repo: &str, result: &str, previous: &str) -> Value {
    json!({
        "repo_name": repo, "result": result,
        "previous": {"head": previous, "branch": previous},
        "error": null, "blocking": null,
    })
}

/// The row of a repository that was not moved and has nothing else to tell.
fn row(repo: &str, result: &str) -> Value {
    json!({
        "repo_name": repo, "result": result, "previous": null, "error": null, "blocking": null,
    })
}

fn blocked(repo: &str, paths: &[&str]) -> Value {
    json!({
        "repo_name": repo, "result": "refused-untracked", "previous": null, "error": null,
        "blocking": paths,
    })
}

fn document(aborted: bool, repos: Vec<Value>) -> Value {
    json!({
        "env": "alpha", "feature_branch": "feat/x", "aborted": aborted, "repos": repos,
        "missing": [],
    })
}

#[test]
fn each_unpinned_worktree_moves_to_the_feature_branch_and_follows_it_and_nothing_is_fetched() {
    let fixture = Fixture::new();
    let feature = fixture.feature(&PROJECTS);
    let before = fixture.states("alpha");
    let beta = fixture.states("beta");
    let remotes = snapshot(&fixture.tree.root().join("remotes"));
    fixture.record_git();

    let ended = fixture.checkout(&["alpha", "feat/x", "--json"]);
    let calls = fixture.calls();

    assert_eq!(
        ended.document("ws checkout"),
        document(
            false,
            vec![
                moved("api", "reset-feature", &before[0].head),
                moved("web", "reset-feature", &before[1].head),
                moved("lib", "reset-feature", &before[2].head),
            ]
        )
    );
    for (index, repo) in TARGETS.iter().enumerate() {
        let worktree = format!("alpha/{repo}");
        assert_eq!(
            fixture.state(&worktree),
            State {
                head: feature[index].clone(),
                on: Some("alpha".to_owned()),
                branch: feature[index].clone(),
                tracking: tracking("feat/x"),
            },
            "{repo}"
        );
        assert_eq!(
            fixture.rev(&worktree, "origin/feat/x"),
            feature[index],
            "{repo}"
        );
        assert_eq!(
            fixture.setting(&worktree, "push.default").as_deref(),
            Some("upstream"),
            "{repo}"
        );
        assert_eq!(fixture.read(&format!("{worktree}/added.txt")), "feat/x\n");
    }
    assert_eq!(fixture.state("alpha/docs"), before[3]);
    assert_eq!(fixture.setting("alpha/docs", "push.default"), None);
    assert_eq!(fixture.states("beta"), beta);
    assert!(!calls.is_empty());
    assert!(
        calls.iter().all(|(_, args)| !args.starts_with("fetch")),
        "{calls:?}"
    );
    assert!(
        calls.iter().all(|(cwd, _)| !cwd.ends_with("docs")),
        "{calls:?}"
    );
    assert_eq!(snapshot(&fixture.tree.root().join("remotes")), remotes);
}

#[test]
fn the_text_is_the_table_the_previous_commits_and_the_count_of_each_move() {
    let fixture = Fixture::new();
    fixture.feature(&["api"]);
    let before = fixture.states("alpha");

    let ended = fixture.checkout(&["alpha", "feat/x"]);

    ended.assert_success("ws checkout");
    assert_eq!(
        ended.stdout,
        format!(
            "REPO  RESULT\n\
             api   reset-feature\n\
             web   reset-main\n\
             lib   reset-main\n\
             \nPrevious commits:\n\
             \x20 api: HEAD was at {0}, alpha at {0}\n\
             \x20 web: HEAD was at {1}, alpha at {1}\n\
             \x20 lib: HEAD was at {2}, alpha at {2}\n\
             \n✓ Checked out alpha → feat/x (1 to feature, 2 from main)\n",
            before[0].head, before[1].head, before[2].head
        )
    );
}

#[test]
fn a_repository_without_the_branch_starts_from_its_main_branch_and_follows_the_branch() {
    let fixture = Fixture::new();
    let feature = fixture.feature(&["api"]);
    let main = fixture.publish("web", "main", &["later.txt"]);
    let before = fixture.states("alpha");
    assert_ne!(before[1].head, main);

    let adopted = fixture.adopted(&["alpha", "feat/x"]);

    assert_eq!(
        adopted["repos"],
        json!([
            moved("api", "reset-feature", &before[0].head),
            moved("web", "reset-main", &before[1].head),
            moved("lib", "reset-main", &before[2].head),
        ])
    );
    assert_eq!(fixture.state("alpha/api").head, feature[0]);
    assert_eq!(
        fixture.state("alpha/web"),
        State {
            head: main.clone(),
            on: Some("alpha".to_owned()),
            branch: main,
            tracking: tracking("feat/x"),
        }
    );
    assert_eq!(
        fixture.setting("alpha/web", "push.default").as_deref(),
        Some("upstream")
    );
}

#[test]
fn a_branch_no_repository_knows_refuses_every_target_and_new_starts_it_from_each_main() {
    let fixture = Fixture::new();
    let before = fixture.states("alpha");

    let refused = fixture.reported(&["alpha", "feat/x"]);
    let forced = fixture.reported(&["alpha", "feat/x", "--force"]);

    let rows: Vec<Value> = TARGETS
        .iter()
        .map(|repo| row(repo, "refused-unknown-branch"))
        .collect();
    assert_eq!(refused, document(true, rows.clone()));
    assert_eq!(forced, document(true, rows));
    assert_eq!(fixture.states("alpha"), before);

    let human = fixture.checkout(&["alpha", "feat/x"]);

    human.assert_reported("ws checkout");
    assert!(
        human.stdout.ends_with(
            "\n✗ alpha not checked out — refused (no changes made). origin/feat/x doesn't resolve in any \
             repo. Run winter ws fetch first if the branch exists on the remote, or re-run with --new to \
             start it from each repo's origin/<main-branch>.\n"
        ),
        "{}",
        human.stdout
    );
    assert_eq!(fixture.states("alpha"), before);

    let adopted = fixture.adopted(&["alpha", "feat/x", "--new"]);

    assert_eq!(
        adopted["repos"],
        json!([
            moved("api", "reset-main", &before[0].head),
            moved("web", "reset-main", &before[1].head),
            moved("lib", "reset-main", &before[2].head),
        ])
    );
    for (index, repo) in TARGETS.iter().enumerate() {
        assert_eq!(
            fixture.state(&format!("alpha/{repo}")),
            State {
                tracking: tracking("feat/x"),
                ..State {
                    head: before[index].head.clone(),
                    on: Some("alpha".to_owned()),
                    branch: before[index].head.clone(),
                    tracking: NOTHING,
                }
            },
            "{repo}"
        );
    }
}

#[test]
fn a_repository_with_neither_ref_is_refused_also_under_force() {
    let fixture = Fixture::new();
    fixture.feature(&["api"]);
    fixture.git(
        "projects/web",
        &["update-ref", "-d", "refs/remotes/origin/main"],
    );
    let before = fixture.states("alpha");

    for args in [
        &["alpha", "feat/x"][..],
        &["alpha", "feat/x", "--force"],
        &["alpha", "feat/x", "--new"],
    ] {
        assert_eq!(
            fixture.reported(args),
            document(true, vec![row("web", "refused-missing-ref")]),
            "{args:?}"
        );
        assert_eq!(fixture.states("alpha"), before, "{args:?}");
    }

    let human = fixture.checkout(&["alpha", "feat/x"]);

    human.assert_reported("ws checkout");
    assert!(
        human.stdout.ends_with(
            "\n✗ alpha not checked out — refused (no changes made). Some repos have no local ref to reset \
             to — run winter ws fetch first.\n"
        ),
        "{}",
        human.stdout
    );
}

#[test]
fn a_changed_tracked_file_refuses_the_whole_command_and_force_discards_it() {
    let fixture = Fixture::new();
    let feature = fixture.feature(&TARGETS);
    fixture.write("alpha/web/README", "changed\n");
    let before = fixture.states("alpha");

    let refused = fixture.reported(&["alpha", "feat/x"]);

    assert_eq!(refused, document(true, vec![row("web", "refused-dirty")]));
    assert_eq!(fixture.states("alpha"), before);
    assert_eq!(fixture.read("alpha/web/README"), "changed\n");

    let human = fixture.checkout(&["alpha", "feat/x"]);

    human.assert_reported("ws checkout");
    assert_eq!(
        human.stdout,
        "REPO  RESULT\nweb   refused-dirty\n\n✗ alpha not checked out — refused (no changes made). Re-run \
         with --force to bypass.\n"
    );
    assert_eq!(fixture.states("alpha"), before);

    let adopted = fixture.adopted(&["alpha", "feat/x", "--force"]);

    assert_eq!(adopted["aborted"], false);
    assert_eq!(adopted["repos"][1]["result"], "reset-feature");
    assert_eq!(fixture.state("alpha/web").head, feature[1]);
    assert_eq!(fixture.read("alpha/web/README"), "x\n");
}

#[test]
fn unpushed_commits_of_head_refuse_the_whole_command_and_force_leaves_them_behind() {
    let fixture = Fixture::new();
    let feature = fixture.feature(&TARGETS);
    let local = fixture.commit_in("alpha/api", "local.txt");
    let before = fixture.states("alpha");

    let refused = fixture.reported(&["alpha", "feat/x"]);

    assert_eq!(
        refused,
        document(true, vec![row("api", "refused-abandonment")])
    );
    assert_eq!(fixture.states("alpha"), before);

    let adopted = fixture.adopted(&["alpha", "feat/x", "--force"]);

    assert_eq!(adopted["repos"][0], moved("api", "reset-feature", &local));
    assert_eq!(fixture.state("alpha/api").head, feature[0]);
}

#[test]
fn unpushed_commits_of_the_env_branch_refuse_while_head_is_detached_or_on_another_branch() {
    let fixture = Fixture::new();
    let feature = fixture.feature(&TARGETS);
    let detached = fixture.commit_in("alpha/api", "local.txt");
    fixture.git(
        "alpha/api",
        &["checkout", "--quiet", "--detach", "origin/main"],
    );
    let elsewhere = fixture.commit_in("alpha/lib", "local.txt");
    fixture.git(
        "alpha/lib",
        &[
            "checkout",
            "--quiet",
            "--no-track",
            "-b",
            "other",
            "origin/main",
        ],
    );
    let before = fixture.states("alpha");
    assert_eq!(before[0].on, None);
    assert_eq!(before[2].on.as_deref(), Some("other"));

    let refused = fixture.reported(&["alpha", "feat/x"]);

    assert_eq!(
        refused,
        document(
            true,
            vec![
                row("api", "refused-abandonment"),
                row("lib", "refused-abandonment"),
            ]
        )
    );
    assert_eq!(fixture.states("alpha"), before);

    let adopted = fixture.adopted(&["alpha", "feat/x", "--force"]);

    assert_eq!(
        adopted["repos"],
        json!([
            {
                "repo_name": "api", "result": "reset-feature",
                "previous": {"head": before[0].head, "branch": detached}, "error": null, "blocking": null,
            },
            moved("web", "reset-feature", &before[1].head),
            {
                "repo_name": "lib", "result": "reset-feature",
                "previous": {"head": before[2].head, "branch": elsewhere}, "error": null, "blocking": null,
            },
        ])
    );
    for (index, repo) in TARGETS.iter().enumerate() {
        let state = fixture.state(&format!("alpha/{repo}"));
        assert_eq!(state.on.as_deref(), Some("alpha"), "{repo}");
        assert_eq!(state.head, feature[index], "{repo}");
    }
}

#[test]
fn an_untracked_file_out_of_the_way_does_not_refuse() {
    let fixture = Fixture::new();
    let feature = fixture.feature(&TARGETS);
    fixture.write("alpha/api/free.txt", "mine\n");
    fixture.write("alpha/api/added.txt.bak", "mine\n");
    fixture.write("alpha/web/adde/d.txt", "mine\n");

    let adopted = fixture.adopted(&["alpha", "feat/x"]);

    assert_eq!(adopted["aborted"], false);
    assert_eq!(fixture.state("alpha/api").head, feature[0]);
    assert_eq!(fixture.read("alpha/api/free.txt"), "mine\n");
    assert_eq!(fixture.read("alpha/web/adde/d.txt"), "mine\n");
}

#[test]
fn an_untracked_file_at_above_or_below_an_incoming_path_refuses_and_force_overwrites_it() {
    let fixture = Fixture::new();
    let files = ["added.txt", "dir/sub/file.txt", "under"];
    let feature: Vec<String> = TARGETS
        .iter()
        .map(|project| fixture.publish(project, "feat/x", &files))
        .collect();
    fixture.write("alpha/api/added.txt", "mine\n");
    fixture.write("alpha/api/free.txt", "mine\n");
    fixture.write("alpha/web/dir", "mine\n");
    fixture.write("alpha/lib/under/inner.txt", "mine\n");
    let before = fixture.states("alpha");

    let refused = fixture.reported(&["alpha", "feat/x"]);

    assert_eq!(
        refused,
        document(
            true,
            vec![
                blocked("api", &["added.txt"]),
                blocked("web", &["dir"]),
                blocked("lib", &["under/inner.txt"]),
            ]
        )
    );
    assert_eq!(fixture.states("alpha"), before);
    assert_eq!(fixture.read("alpha/api/added.txt"), "mine\n");
    assert_eq!(fixture.read("alpha/web/dir"), "mine\n");
    assert_eq!(fixture.read("alpha/lib/under/inner.txt"), "mine\n");

    let human = fixture.checkout(&["alpha", "feat/x"]);

    human.assert_reported("ws checkout");
    assert_eq!(
        human.stdout,
        "REPO  RESULT\n\
         api   refused-untracked\n\
         web   refused-untracked\n\
         lib   refused-untracked\n\
         \nUntracked files in the way:\n\
         \x20 api: added.txt\n\
         \x20 web: dir\n\
         \x20 lib: under/inner.txt\n\
         \n✗ alpha not checked out — refused (no changes made). Re-run with --force to bypass.\n"
    );
    assert_eq!(fixture.states("alpha"), before);

    let adopted = fixture.adopted(&["alpha", "feat/x", "--force"]);

    assert_eq!(adopted["aborted"], false);
    for (index, repo) in TARGETS.iter().enumerate() {
        assert_eq!(adopted["repos"][index]["result"], "reset-feature", "{repo}");
        assert_eq!(adopted["repos"][index]["blocking"], Value::Null, "{repo}");
        assert_eq!(
            fixture.state(&format!("alpha/{repo}")).head,
            feature[index],
            "{repo}"
        );
    }
    assert_eq!(fixture.read("alpha/api/added.txt"), "feat/x\n");
    assert_eq!(fixture.read("alpha/api/free.txt"), "mine\n");
    assert_eq!(fixture.read("alpha/web/dir/sub/file.txt"), "feat/x\n");
    assert_eq!(fixture.read("alpha/lib/under"), "feat/x\n");
}

#[test]
fn an_abandonment_probe_with_no_main_ref_to_count_against_ends_the_command_before_any_move() {
    let fixture = Fixture::new();
    fixture.feature(&TARGETS);
    fixture.git(
        "projects/web",
        &["update-ref", "-d", "refs/remotes/origin/main"],
    );
    let before = fixture.states("alpha");

    for args in [&["alpha", "feat/x"][..], &["alpha", "feat/x", "--json"]] {
        let ended = fixture
            .checkout(args)
            .wrote_nothing(1, "a probe that fails");

        let Termination::Repo(error) = &ended else {
            panic!("{ended:?}");
        };
        let text = error.to_string();
        assert!(text.contains("web"), "{text}");
        assert_eq!(error.subcommand.as_deref(), Some("rev-list"));
        assert_eq!(fixture.states("alpha"), before);
    }
}

#[test]
fn the_main_token_connects_each_env_branch_to_the_main_branch_of_its_own_project() {
    let config = "main_branch = \"main\"\nenv_aliases = [\"alpha\", \"beta\"]\n\n\
        [[project_repository]]\nname = \"api\"\n\n\
        [[project_repository]]\nname = \"web\"\nmain_branch = \"trunk\"\n";
    let fixture = Fixture::configured(config, &["api", "web"]);
    let main = fixture.publish("api", "main", &["later.txt"]);
    let trunk = fixture.publish("web", "trunk", &["trunk.txt"]);
    let api = fixture.rev("alpha/api", "HEAD");
    let web = fixture.rev("alpha/web", "HEAD");

    let adopted = fixture.adopted(&["alpha", "{main}"]);

    assert_eq!(
        adopted,
        json!({
            "env": "alpha", "feature_branch": "{main}", "aborted": false,
            "repos": [moved("api", "reset-feature", &api), moved("web", "reset-feature", &web)],
            "missing": [],
        })
    );
    assert_eq!(
        fixture.state("alpha/api"),
        State {
            head: main.clone(),
            on: Some("alpha".to_owned()),
            branch: main,
            tracking: tracking("main"),
        }
    );
    assert_eq!(
        fixture.state("alpha/web"),
        State {
            head: trunk.clone(),
            on: Some("alpha".to_owned()),
            branch: trunk,
            tracking: tracking("trunk"),
        }
    );
}

#[test]
fn an_unknown_ref_token_refuses_the_command_before_any_git_call() {
    let fixture = Fixture::new();
    let before = snapshot(&fixture.root);
    fixture.record_git();

    let ended = fixture.checkout(&["alpha", "{nope}"]);
    let calls = fixture.calls();

    let ended = ended.wrote_nothing(1, "an unknown token");
    assert!(
        matches!(
            &ended,
            Termination::Command(error) if matches!(
                &**error,
                CommandError::RefToken(RefTokenError::Unknown { token, .. }) if token == "nope"
            )
        ),
        "{ended:?}"
    );
    assert_eq!(calls, []);
    assert_eq!(snapshot(&fixture.root), before);
}

#[test]
fn a_tracking_write_that_fails_stops_the_run_on_the_new_commit_with_the_rest_untouched() {
    let fixture = Fixture::new();
    let feature = fixture.feature(&TARGETS);
    let before = fixture.states("alpha");
    fixture.lock_config("web");

    let stopped = fixture.reported(&["alpha", "feat/x"]);

    assert_eq!(stopped["aborted"], false);
    assert_eq!(
        stopped["repos"][0],
        moved("api", "reset-feature", &before[0].head)
    );
    assert_eq!(stopped["repos"][1]["result"], "failed");
    assert_eq!(
        stopped["repos"][1]["previous"],
        json!({"head": before[1].head, "branch": before[1].head})
    );
    let error = stopped["repos"][1]["error"].as_str().expect("an error");
    assert!(
        error.starts_with("upstream write failed for web")
            && error.contains("branch.alpha.remote")
            && error.contains("stderr:"),
        "{error}"
    );
    assert_eq!(stopped["repos"][2], row("lib", "unattempted"));
    assert_eq!(
        fixture.state("alpha/api"),
        State {
            head: feature[0].clone(),
            on: Some("alpha".to_owned()),
            branch: feature[0].clone(),
            tracking: tracking("feat/x"),
        }
    );
    assert_eq!(
        fixture.state("alpha/web"),
        State {
            head: feature[1].clone(),
            on: Some("alpha".to_owned()),
            branch: feature[1].clone(),
            tracking: NOTHING,
        }
    );
    assert_eq!(fixture.state("alpha/lib"), before[2]);

    // The lock is still held, and `beta` has moved nowhere yet.
    let beta = fixture.states("beta");
    let human = fixture.checkout(&["beta", "feat/x"]);

    human.assert_reported("ws checkout");
    assert_eq!(human.stderr, "");
    let (table, rest) = human
        .stdout
        .split_once("\n\n✗ ")
        .expect("the stopped lines");
    assert_eq!(
        table,
        format!(
            "REPO  RESULT\n\
             api   reset-feature\n\
             web   failed\n\
             lib   unattempted\n\
             \nPrevious commits:\n\
             \x20 api: HEAD was at {0}, beta at {0}\n\
             \x20 web: HEAD was at {1}, beta at {1}",
            beta[0].head, beta[1].head
        )
    );
    assert!(
        rest.starts_with("beta stopped at web — nothing was rolled back.\n  "),
        "{rest}"
    );
    assert!(
        rest.ends_with(
            "\n  web is on origin/feat/x with its old tracking.\n  Already moved: api\n  Not attempted: \
             lib\n"
        ),
        "{rest}"
    );
}

#[test]
fn a_move_that_fails_stops_the_run_with_no_previous_and_the_worktree_as_it_was() {
    let fixture = Fixture::new();
    fixture.feature(&TARGETS);
    let before = fixture.states("alpha");
    let git_dir = fixture.git("alpha/api", &["rev-parse", "--absolute-git-dir"]);
    fs::write(PathBuf::from(git_dir).join("index.lock"), "").expect("a held lock");

    let stopped = fixture.reported(&["alpha", "feat/x"]);

    assert_eq!(stopped["aborted"], false);
    assert_eq!(stopped["repos"][0]["result"], "failed");
    assert_eq!(stopped["repos"][0]["previous"], Value::Null);
    let error = stopped["repos"][0]["error"].as_str().expect("an error");
    assert!(error.contains("index.lock"), "{error}");
    assert_eq!(stopped["repos"][1], row("web", "unattempted"));
    assert_eq!(stopped["repos"][2], row("lib", "unattempted"));
    assert_eq!(fixture.states("alpha"), before);

    let human = fixture.checkout(&["alpha", "feat/x"]);

    human.assert_reported("ws checkout");
    assert!(
        human.stdout.ends_with(
            "\n  api did not move: its HEAD, branch, and tracking are as they were. git may have updated its \
             files: check git status there.\n  Not attempted: web, lib\n"
        ),
        "{}",
        human.stdout
    );
    assert!(
        !human.stdout.contains("Previous commits"),
        "{}",
        human.stdout
    );
    assert_eq!(fixture.states("alpha"), before);
}

#[test]
fn a_name_that_is_no_environment_is_refused_before_any_git_call() {
    let fixture = Fixture::new();
    assert_eq!(
        fixture.git("projects/api", &["config", "--get", "maintenance.auto"]),
        "false"
    );
    fixture.feature(&TARGETS);
    let before = snapshot(&fixture.root);
    fixture.record_git();

    let reserved = fixture.checkout(&["projects", "feat/x"]);
    let glob = fixture.checkout(&["a*", "feat/x"]);
    let unknown = fixture.checkout(&["nope", "feat/x", "--json"]);
    let calls = fixture.calls();

    let ended = reserved.wrote_nothing(1, "a reserved name");
    assert!(
        matches!(
            &ended,
            Termination::Command(error)
                if matches!(**error, CommandError::EnvName(EnvNameError::Reserved { .. }))
        ),
        "{ended:?}"
    );
    let ended = glob.wrote_nothing(1, "a glob");
    assert!(
        matches!(
            &ended,
            Termination::Command(error) if matches!(**error, CommandError::EnvName(_))
        ),
        "{ended:?}"
    );
    let ended = unknown.wrote_nothing(1, "an unknown env");
    assert!(
        matches!(
            &ended,
            Termination::Command(error)
                if matches!(**error, CommandError::Selection(SelectionError::UnknownEnv { .. }))
        ),
        "{ended:?}"
    );
    assert_eq!(calls, []);
    let after = snapshot(&fixture.root);
    let changed: Vec<_> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(changed.is_empty(), "changed paths: {changed:?}");
}

#[test]
fn an_absent_worktree_is_warned_and_named_and_the_others_are_adopted() {
    let fixture = Fixture::new();
    fixture.feature(&TARGETS);
    fs::remove_dir_all(fixture.root.join("alpha/api")).expect("a removal");

    let ended = fixture.checkout(&["alpha", "feat/x", "--json"]);

    ended.assert_succeeded("ws checkout");
    assert_eq!(
        ended.stderr,
        "warning: alpha/api — missing on disk (run `winter ws init alpha`)\n"
    );
    let document: Value = serde_json::from_str(&ended.stdout).expect("a document");
    assert_eq!(
        document["missing"],
        json!([{"env": "alpha", "repo": "api", "reason": "absent"}])
    );
    let adopted: Vec<&str> = document["repos"]
        .as_array()
        .expect("the repos")
        .iter()
        .map(|row| row["repo_name"].as_str().expect("a name"))
        .collect();
    assert_eq!(adopted, ["web", "lib"]);
    assert_eq!(fixture.state("alpha/web").tracking, tracking("feat/x"));
}

#[test]
fn the_drift_notice_is_written_on_stderr_also_under_json() {
    let fixture = Fixture::new();
    fixture.feature(&TARGETS);
    fs::create_dir(fixture.root.join("projects/stray")).expect("a directory");
    let notice = "warning: Config and projects/ have drifted — undeclared in config: stray\n";

    let document = fixture.checkout(&["alpha", "feat/x", "--json"]);
    let human = fixture.checkout(&["beta", "feat/x"]);

    document.assert_succeeded("ws checkout --json");
    assert_eq!(document.stderr, notice);
    let parsed: Value = serde_json::from_str(&document.stdout).expect("a document");
    assert_eq!(parsed["aborted"], false);
    human.assert_succeeded("ws checkout");
    assert_eq!(human.stderr, notice);
    assert!(
        human
            .stdout
            .ends_with("\n✓ Checked out beta → feat/x (3 to feature)\n"),
        "{}",
        human.stdout
    );
}

#[test]
fn an_inherited_git_dir_does_not_turn_the_checkout_on_another_repository() {
    let fixture = Fixture::new();
    let feature = fixture.feature(&TARGETS);
    let other = fixture.state("beta/web");
    let git_dir = fixture.git("beta/web", &["rev-parse", "--absolute-git-dir"]);
    let work_tree = fixture.root.join("beta/web");
    fixture.write("beta/web/README.md", "changed\n");

    let ended = InProcess::new(&["ws", "checkout", "alpha", "feat/x", "--force"])
        .cwd(&fixture.root)
        .pinned(&fixture.tree.env())
        .env("GIT_DIR", &git_dir)
        .env("GIT_WORK_TREE", work_tree.to_str().expect("UTF-8"))
        .run();

    ended.assert_success("an inherited GIT_DIR");
    assert_eq!(fixture.state("alpha/api").head, feature[0]);
    assert_eq!(fixture.state("alpha/web").head, feature[1]);
    assert_eq!(fixture.state("beta/web"), other);
    assert_eq!(fixture.read("beta/web/README.md"), "changed\n");
}

#[test]
fn a_feature_branch_that_is_no_branch_name_is_refused_before_any_git_call() {
    let fixture = Fixture::new();
    fixture.feature(&TARGETS);
    let before = snapshot(&fixture.root);
    fixture.record_git();

    for args in [
        &["alpha", "feat/x~1"][..],
        &["alpha", "", "--new"],
        &["alpha", "bad name..x", "--new", "--force"],
    ] {
        let ended = fixture.checkout(args);

        assert!(
            matches!(
                ended.wrote_nothing(1, &format!("{args:?}")),
                Termination::Command(error)
                    if matches!(*error, CommandError::History(HistoryError::NotABranchName { .. }))
            ),
            "{args:?}"
        );
    }
    assert_eq!(fixture.calls(), []);
    assert_eq!(snapshot(&fixture.root), before);
}

/// Gives the repository of `project` a `post-checkout` hook that fails, which git runs once it has moved.
fn failing_hook(fixture: &Fixture, project: &str) {
    let hook = format!("projects/{project}/.git/hooks/post-checkout");
    fixture.write(&hook, "#!/bin/sh\nexit 1\n");
    let executable = fs::Permissions::from_mode(0o755);
    fs::set_permissions(fixture.root.join(hook), executable).expect("an executable hook");
}

#[test]
fn a_checkout_that_fails_after_it_moved_reports_where_the_worktree_was() {
    let fixture = Fixture::new();
    let feature = fixture.feature(&TARGETS);
    let local = fixture.commit_in("alpha/web", "local.txt");
    let before = fixture.states("alpha");
    failing_hook(&fixture, "web");

    let stopped = fixture.reported(&["alpha", "feat/x", "--force"]);

    assert_eq!(stopped["repos"][1]["result"], "failed");
    assert_eq!(
        stopped["repos"][1]["previous"],
        json!({"head": local, "branch": local})
    );
    assert_eq!(stopped["repos"][2], row("lib", "unattempted"));
    assert_eq!(
        fixture.state("alpha/web"),
        State {
            head: feature[1].clone(),
            on: Some("alpha".to_owned()),
            branch: feature[1].clone(),
            tracking: before[1].tracking.clone(),
        }
    );

    failing_hook(&fixture, "api");
    let human = fixture.checkout(&["beta", "feat/x"]);

    human.assert_reported("ws checkout");
    assert!(
        human.stdout.contains("\nPrevious commits:\n  api: HEAD was at ")
            && human.stdout.contains(
                "\n  api moved before git failed: its HEAD, its branch beta, or both are on origin/feat/x, \
                 with its old tracking. Check git status there.\n"
            ),
        "{}",
        human.stdout
    );
}

#[test]
fn a_branch_moved_by_a_checkout_that_could_not_move_head_is_reported_as_moved() {
    let fixture = Fixture::new();
    let feature = fixture.feature(&TARGETS);
    fixture.git("alpha/api", &["checkout", "--quiet", "--detach"]);
    let before = fixture.state("alpha/api");
    let git_dir = fixture.git("alpha/api", &["rev-parse", "--absolute-git-dir"]);
    fs::write(PathBuf::from(git_dir).join("HEAD.lock"), "").expect("a held lock");

    let stopped = fixture.reported(&["alpha", "feat/x"]);

    assert_eq!(stopped["repos"][0]["result"], "failed");
    assert_eq!(
        stopped["repos"][0]["previous"],
        json!({"head": before.head, "branch": before.branch})
    );
    let after = fixture.state("alpha/api");
    assert_eq!((after.head, after.on), (before.head, None));
    assert_eq!(after.branch, feature[0]);
}

#[test]
fn a_checkout_that_could_not_write_the_branch_has_no_previous_though_it_updated_the_files() {
    let fixture = Fixture::new();
    fixture.feature(&TARGETS);
    let before = fixture.states("alpha");
    fixture.write("projects/api/.git/refs/heads/alpha.lock", "");

    let stopped = fixture.reported(&["alpha", "feat/x"]);

    assert_eq!(stopped["repos"][0]["result"], "failed");
    assert_eq!(stopped["repos"][0]["previous"], Value::Null);
    assert_eq!(fixture.states("alpha"), before);
    assert_eq!(fixture.read("alpha/api/added.txt"), "feat/x\n");
}
