//! `env list`: the environments of a fixture workspace and the branch each follows, read without a write to
//! its tree and with no git call that writes.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use winter_workspace_core::Termination;
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;

use in_process::{Ended, InProcess};

const CONFIG: &str = "\
env_aliases = [\"alpha\", \"beta\"]

[[project_repository]]
name = \"api\"

[[project_repository]]
name = \"web\"
";

/// `env list` with `args` after it in `root`, under the pinned environment of `tree`.
fn list(tree: &TempTree, root: &Path, args: &[&str]) -> Ended {
    InProcess::new(&[&["env", "list"], args].concat())
        .cwd(root)
        .pinned(&tree.env())
        .run()
}

fn text(path: &Path) -> &str {
    path.to_str().expect("a fixture path of plain characters")
}

/// The values of a workspace, none of them the default, as the configuration file declares them.
const VALUES: &str = "\
service_prefix = \"acme\"
main_branch = \"trunk\"
base_port = 5000
ports_per_env = 30
";

/// The element of the document for an environment of a workspace with the values of `VALUES`.
fn element(root: &Path, name: &str, index: i64, branch: Option<&str>, distinct: u32) -> Value {
    json!({
        "environment": {
            "workspace": {"root_path": text(root), "service_prefix": "acme", "main_branch": "trunk",
                "base_port": 5000, "ports_per_env": 30},
            "name": name, "index": index, "path": text(&root.join(name)),
        },
        "feature_branch": branch,
        "distinct_remote_count": distinct,
        "extensions": {},
    })
}

/// A fixture workspace of `config` and `state` that holds each of `directories`, as plain directories.
fn plain(tree: &TempTree, config: &str, state: &str, directories: &[&str]) -> PathBuf {
    let mut builder = WorkspaceBuilder::new(tree).config(config).state(state);
    for directory in directories {
        builder = builder.file(&format!("{directory}/README.md"), b"x\n");
    }
    builder.build().expect("a workspace").root
}

#[test]
fn environments_are_listed_by_ascending_index_in_the_document_and_the_table() {
    let tree = TempTree::new().expect("an isolated tree");
    // Neither the order of the names nor that of the candidates, aliases and then recorded names, is the order
    // of the indexes. Nothing records an index for either alias.
    let config = format!(
        "{VALUES}env_aliases = [\"yankee\", \"bravo\"]\n\n\
         [[project_repository]]\nname = \"api\"\n\n[[project_repository]]\nname = \"web\"\n"
    );
    let root = plain(
        &tree,
        &config,
        "[env_index]\nkilo = 20\nlima = 15\n",
        &[
            "kilo/api",
            "lima/web",
            "bravo/api",
            "yankee/web",
            "projects/api",
            "projects/web",
        ],
    );

    let document = list(&tree, &root, &["--json"]).document("env list");
    let human = list(&tree, &root, &[]);

    assert_eq!(
        document,
        json!([
            element(&root, "yankee", 1, None, 0),
            element(&root, "bravo", 2, None, 0),
            element(&root, "lima", 15, None, 0),
            element(&root, "kilo", 20, None, 0),
        ])
    );
    assert!(matches!(human.termination, Termination::Success));
    assert_eq!(human.stderr, "");
    assert_eq!(
        human.stdout,
        "ENV     FEATURE BRANCH  STATUS\n\
         yankee  -               -\n\
         bravo   -               -\n\
         lima    -               -\n\
         kilo    -               -\n"
    );
}

#[test]
fn a_workspace_with_no_environment_gives_the_header_row_alone_and_an_empty_array() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = plain(&tree, "# nothing\n", "", &[]);

    assert_eq!(
        list(&tree, &root, &["--json"]).document("env list"),
        json!([])
    );
    let human = list(&tree, &root, &[]);
    assert!(matches!(human.termination, Termination::Success));
    assert_eq!(human.stdout, "ENV  FEATURE BRANCH  STATUS\n");
    assert_eq!(human.stderr, "");
}

/// A workspace whose projects `projects` each have a source checkout and a worktree in `alpha`, on a branch
/// `alpha` that follows nothing yet.
struct Cloned {
    tree: TempTree,
    root: PathBuf,
}

impl Cloned {
    fn new(config: &str, projects: &[&str]) -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let mut builder = WorkspaceBuilder::new(&tree).config(config);
        for project in projects {
            let seed = CommitSpec {
                message: "seed".to_owned(),
                files: vec![("README".to_owned(), b"x\n".to_vec())],
                ..CommitSpec::default()
            };
            builder = builder
                .remote(project, vec![seed])
                .project(project)
                .env_worktree("alpha", project);
        }
        let root = builder.build().expect("a workspace").root;
        Self { tree, root }
    }

    fn git(&self, project: &str, args: &[&str]) {
        let git = Git::new(&self.tree).expect("git");
        git.run(&self.root.join("alpha").join(project), args)
            .expect("a git call");
    }

    /// Makes the branch of the worktree of `project` follow `merge` on `remote`, whether or not it exists.
    fn follow(&self, project: &str, remote: &str, merge: &str) {
        self.git(project, &["config", "branch.alpha.remote", remote]);
        self.git(project, &["config", "branch.alpha.merge", merge]);
    }

    /// The feature branch and the distinct remote count of `alpha`, from a run that writes nothing else.
    #[track_caller]
    fn branches(&self) -> (Value, Value) {
        let document = list(&self.tree, &self.root, &["--json"]).document("env list");
        assert_eq!(document.as_array().map(Vec::len), Some(1), "{document}");
        (
            document[0]["feature_branch"].clone(),
            document[0]["distinct_remote_count"].clone(),
        )
    }
}

const TWO: &str = "\
[[project_repository]]
name = \"api\"

[[project_repository]]
name = \"web\"
";

#[test]
fn a_connected_branch_that_was_never_pushed_is_the_feature_branch() {
    let cloned = Cloned::new(TWO, &["api", "web"]);
    cloned.follow("web", "origin", "refs/heads/feature/new");
    cloned.follow("api", "origin", "refs/heads/feature/new");

    assert_eq!(cloned.branches(), (json!("feature/new"), json!(1)));
}

#[test]
fn the_first_worktree_that_follows_origin_names_the_branch_and_two_upstreams_count_two() {
    // The first declared project is last by name, and so is its branch.
    let config = "\
[[project_repository]]
name = \"web\"

[[project_repository]]
name = \"api\"
";
    let cloned = Cloned::new(config, &["web", "api"]);
    cloned.follow("web", "origin", "refs/heads/two");
    cloned.follow("api", "origin", "refs/heads/one");

    assert_eq!(cloned.branches(), (json!("two"), json!(2)));
    let human = list(&cloned.tree, &cloned.root, &[]);
    assert!(matches!(human.termination, Termination::Success));
    assert_eq!(
        human.stdout,
        "ENV    FEATURE BRANCH  STATUS\n\
         alpha  two             -\n"
    );

    cloned.follow("web", "elsewhere", "refs/heads/two");
    assert_eq!(cloned.branches(), (json!("one"), json!(1)));
}

#[test]
fn a_detached_worktree_another_remote_and_a_ref_that_is_no_branch_give_no_branch() {
    let cloned = Cloned::new(TWO, &["api", "web"]);
    cloned.follow("api", "origin", "refs/heads/one");
    cloned.git("api", &["checkout", "--detach"]);
    cloned.follow("web", "upstream", "refs/heads/two");

    assert_eq!(cloned.branches(), (Value::Null, json!(0)));

    cloned.follow("web", "origin", "refs/tags/v1");
    assert_eq!(cloned.branches(), (Value::Null, json!(0)));
}

#[test]
fn an_absent_worktree_gives_no_branch_and_no_warning_and_a_pinned_one_is_not_read() {
    let config = "\
[[project_repository]]
name = \"gone\"

[[project_repository]]
name = \"api\"
pinned = true

[[project_repository]]
name = \"web\"
";
    let cloned = Cloned::new(config, &["api", "web"]);
    std::fs::create_dir(cloned.root.join("projects/gone")).expect("a source checkout");
    cloned.follow("api", "origin", "refs/heads/pinned");

    // `document` asserts an empty stderr.
    assert_eq!(cloned.branches(), (Value::Null, json!(0)));

    cloned.follow("web", "origin", "refs/heads/two");
    assert_eq!(cloned.branches(), (json!("two"), json!(1)));
}

#[test]
fn the_drift_notice_and_then_one_warning_for_each_registry_finding_precede_a_success() {
    let tree = TempTree::new().expect("an isolated tree");
    // `far` is out of the band, `mine` is on an alias slot, `beta` is off its position, and `one` and `two`
    // share an index.
    let root = plain(
        &tree,
        CONFIG,
        "[env_index]\nfar = 99\nmine = 1\nbeta = 30\none = 20\ntwo = 20\n",
        &["projects/api", "projects/web", "projects/stray"],
    );

    let ended = list(&tree, &root, &["--json"]);

    assert!(matches!(ended.termination, Termination::Success));
    assert_eq!(ended.stdout, "[]\n");
    assert_eq!(
        ended.stderr,
        "warning: Config and projects/ have drifted — undeclared in config: stray\n\
         env far is recorded at index 99, which is out of range\n\
         env mine is recorded at index 1, which is the slot of alias alpha\n\
         alias beta is recorded at index 30, off its position 2\n\
         index 20 is recorded for more than one env: one, two\n"
    );
}

#[test]
fn a_state_file_that_does_not_parse_exits_1_with_nothing_on_stdout() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = plain(&tree, CONFIG, "[env_index\n", &["alpha/api"]);

    for args in [&[][..], &["--json"]] {
        let ended = list(&tree, &root, args);

        assert_eq!(ended.stdout, "", "{args:?}");
        assert_eq!(ended.termination.exit_code(), 1, "{args:?}");
        assert!(
            matches!(ended.termination, Termination::Config(_)),
            "{:?}",
            ended.termination
        );
    }
}

#[test]
fn a_git_that_fails_exits_1_with_nothing_on_stdout() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = plain(&tree, CONFIG, "", &["projects/api", "projects/web"]);
    std::fs::create_dir_all(root.join("alpha/api")).expect("a worktree");
    std::fs::write(root.join("alpha/api/.git"), "gitdir: /nowhere\n").expect("a git file");

    let ended = list(&tree, &root, &["--json"]);

    assert_eq!(ended.stdout, "");
    assert_eq!(ended.termination.exit_code(), 1);
    assert!(
        matches!(ended.termination, Termination::Repo(_)),
        "{:?}",
        ended.termination
    );
}

#[test]
fn a_run_changes_no_file_starts_only_reading_git_calls_and_notes_the_drift() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = plain(
        &tree,
        CONFIG,
        "[env_index]\nalpha = 1\n",
        &["projects/api", "projects/web", "projects/stray"],
    );
    for project in ["api", "web"] {
        let worktree = root.join("alpha").join(project);
        std::fs::create_dir_all(&worktree).expect("a worktree");
        std::fs::write(worktree.join(".git"), "gitdir: /nowhere\n").expect("a git file");
    }
    // A stand-in that records each call and answers it as a branch that follows `origin`.
    let record = tree.root().join("calls/git");
    let script = format!(
        "#!/bin/sh\n\
         echo \"$*\" >>'{}'\n\
         case \"$*\" in\n\
         symbolic-ref*) echo refs/heads/topic ;;\n\
         *branch.topic.remote) echo origin ;;\n\
         *branch.topic.merge) echo refs/heads/topic ;;\n\
         esac\n",
        text(&record)
    );
    let stub = tree.root().join("bin/git");
    std::fs::write(&stub, script).expect("the stand-in");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("a mode");
    let before = snapshot(&root);

    let ended = list(&tree, &root, &["--json"]);

    assert!(matches!(ended.termination, Termination::Success));
    assert_eq!(
        ended.stderr,
        "warning: Config and projects/ have drifted — undeclared in config: stray\n"
    );
    let document: Value = serde_json::from_str(&ended.stdout).expect("JSON");
    assert_eq!(document[0]["feature_branch"], "topic");
    assert_eq!(snapshot(&root), before);
    let calls = std::fs::read_to_string(&record).expect("the calls");
    let each = [
        "symbolic-ref --quiet HEAD",
        "config --get branch.topic.remote",
        "config --get branch.topic.merge",
    ];
    assert_eq!(calls.lines().collect::<Vec<_>>(), [each, each].concat());
}
