//! `ws status`: source checkouts, worktrees, and a standalone cloned from fixture remotes, run through the host's
//! git, with every document judged against a copy of the reference's v1 schema.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use serde_json::{Value, json};
use winter_workspace_core::Termination;
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;
#[path = "support/json_schema.rs"]
mod json_schema;
#[path = "support/stand_in_git.rs"]
mod stand_in_git;

use in_process::{Ended, InProcess};

/// The reference's `schemas/ws-status-v1.json`, byte for byte.
const SCHEMA: &str = include_str!("data/ws-status-v1.json");

fn schema() -> Value {
    serde_json::from_str(SCHEMA).expect("the schema")
}

#[track_caller]
fn assert_valid(document: &Value) {
    assert_eq!(
        json_schema::validate(&schema(), document),
        Vec::<String>::new(),
        "{document}"
    );
}

/// The smallest document the schema admits, with one worktree row, one orphan, and one pin.
fn minimal() -> Value {
    json!({
        "schema_version": 1,
        "environments": [{
            "name": "alpha", "index": 1, "port_base": 4020, "feature_branch": null,
            "worktrees": [{
                "repo": "api", "branch": "alpha", "upstream": null, "ahead": 0, "behind": 0,
                "tracking_ahead": 0, "tracking_behind": 0, "tracking_ref_present": false, "staged": 0,
                "unstaged": 0, "untracked": 0, "dirty": 0, "last_commit_subject": null, "pinned": false,
                "main_branch": "main",
            }],
            "extensions": {},
        }],
        "projects": [],
        "standalones": [],
        "workspace": {
            "root_path": "/ws", "extensions": [],
            "orphans": [{"kind": "project_clone", "path": "/ws/a", "safe_to_remove": true, "notes": ""}],
            "drift_missing": [], "drift_undeclared": [],
            "standalone_pins": [{
                "name": "lib", "ref": "main", "kind": null, "locked_commit": null,
                "config_ref_drift": false, "head_drift": false, "head_commit": null,
            }],
        },
        "dashboard": {"configured_layout": "auto", "resolved_layout": "list"},
    })
}

#[test]
fn the_validator_passes_a_document_the_schema_admits() {
    assert_valid(&minimal());
}

/// A change of a document.
type Change = fn(&mut Value);

#[test]
fn the_validator_finds_each_way_a_document_breaks_the_schema() {
    let row = "/environments/0/worktrees/0";
    let breaks: [(&str, Change); 6] = [
        ("lacks \"repo\"", |d| {
            d["environments"][0]["worktrees"][0]
                .as_object_mut()
                .expect("a row")
                .remove("repo");
        }),
        ("is not allowed", |d| {
            d["environments"][0]["worktrees"][0]["more"] = json!(1);
        }),
        ("is not of type", |d| {
            d["environments"][0]["worktrees"][0]["ahead"] = json!("1");
        }),
        ("is below 0", |d| {
            d["environments"][0]["worktrees"][0]["dirty"] = json!(-1);
        }),
        ("is none of", |d| {
            d["workspace"]["standalone_pins"][0]["kind"] = json!("tree");
        }),
        ("is not 1", |d| d["schema_version"] = json!(2)),
    ];

    for (expected, change) in breaks {
        let mut document = minimal();
        change(&mut document);

        let violations = json_schema::validate(&schema(), &document);

        assert_eq!(violations.len(), 1, "{expected}: {violations:?}");
        assert!(violations[0].contains(expected), "{violations:?}");
    }
    let mut document = minimal();
    document["environments"][0]["worktrees"][0]["repo"] = json!(null);
    assert!(json_schema::validate(&schema(), &document)[0].starts_with(row));
}

#[test]
#[should_panic(expected = "does not read the schema keyword \"pattern\"")]
fn the_validator_refuses_a_keyword_it_does_not_read() {
    json_schema::validate(
        &json!({"type": "object", "properties": {"a": {"pattern": "x"}}}),
        &json!({}),
    );
}

/// A workspace of the projects `api` and `web`, each with a worktree in `alpha` and `beta`, and of the
/// standalone `lib`, every one cloned from a remote of its own on `main`. No worktree tracks anything.
struct Fixture {
    tree: TempTree,
    root: PathBuf,
}

const CONFIG: &str = "main_branch = \"main\"\nenv_aliases = [\"alpha\", \"beta\"]\n\n\
    [[project_repository]]\nname = \"api\"\n\n[[project_repository]]\nname = \"web\"\n\n\
    [[standalone_repository]]\nname = \"lib\"\n";

const WORKTREES: [&str; 4] = ["alpha/api", "alpha/web", "beta/api", "beta/web"];

impl Fixture {
    fn new() -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let envs = ["alpha", "beta"];
        let seed = CommitSpec {
            message: "seed".to_owned(),
            files: vec![("README".to_owned(), b"seed\n".to_vec())],
            ..CommitSpec::default()
        };
        let root = WorkspaceBuilder::new(&tree)
            .config(CONFIG)
            .seeded_project("api", &envs)
            .seeded_project("web", &envs)
            .remote("lib", vec![seed])
            .build()
            .expect("a workspace")
            .root;
        let fixture = Self { tree, root };
        fixture.clone_remote("lib", "lib");
        fixture
    }

    fn git_support(&self) -> Git<'_> {
        Git::new(&self.tree).expect("git")
    }

    fn git(&self, repository: &str, args: &[&str]) {
        self.git_support()
            .run(&self.root.join(repository), args)
            .expect("git output");
    }

    fn clone_remote(&self, name: &str, at: &str) {
        self.git_support()
            .clone_remote(name, &self.root.join(at))
            .expect("a clone");
    }

    /// Makes every worktree track a branch of its remote that holds what it holds.
    fn track_everything(&self) {
        for worktree in WORKTREES {
            let env = worktree.split('/').next().expect("an environment");
            self.git(
                worktree,
                &["push", "--quiet", "--set-upstream", "origin", env],
            );
        }
    }

    fn write(&self, file: &str, text: &str) {
        fs::write(self.root.join(file), text).expect("a file");
    }

    fn invocation(&self, args: &[&str]) -> InProcess {
        InProcess::new(&[&["ws", "status"], args].concat())
            .cwd(&self.root)
            .pinned(&self.tree.env())
    }

    fn status(&self, args: &[&str]) -> Ended {
        self.invocation(args).run()
    }

    /// The document of a `--json` run with `args`, which is its whole stdout, and its ending.
    #[track_caller]
    fn document(&self, args: &[&str]) -> (Value, Ended) {
        let ended = self.status(&[&["--json"], args].concat());
        let document = serde_json::from_str(&ended.stdout)
            .unwrap_or_else(|error| panic!("{error}: {:?}: {:?}", ended.stdout, ended.termination));
        assert_valid(&document);
        (document, ended)
    }
}

#[test]
fn status_observes_clean_checkouts_without_refreshing_their_indexes() {
    let fixture = Fixture::new();
    let checkouts = ["projects/api", "alpha/api", "lib"];
    let indexes: Vec<_> = checkouts
        .iter()
        .map(|checkout| {
            let root = fixture.root.join(checkout);
            let tracked = fs::File::options()
                .write(true)
                .open(root.join("README"))
                .expect("tracked file");
            tracked
                .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH))
                .expect("stale stat information");
            let index = fixture
                .git_support()
                .run(&root, &["rev-parse", "--git-path", "index"])
                .expect("index path");
            root.join(index.trim())
        })
        .collect();
    let before: Vec<_> = indexes
        .iter()
        .map(|path| {
            let meta = fs::metadata(path).expect("index");
            (
                meta.ino(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
                fs::read(path).expect("index bytes"),
            )
        })
        .collect();

    let (document, ended) = fixture.document(&[]);
    assert_exit(&ended, 0);
    assert_eq!(row(&document, "alpha", "api")["dirty"], 0);
    for (path, expected) in indexes.iter().zip(before) {
        assert_eq!(
            {
                let meta = fs::metadata(path).expect("index");
                (
                    meta.ino(),
                    meta.mtime(),
                    meta.mtime_nsec(),
                    meta.ctime(),
                    meta.ctime_nsec(),
                    fs::read(path).expect("index bytes"),
                )
            },
            expected,
            "index changed: {}",
            path.display()
        );
    }
}

#[test]
fn standalone_counts_untracked_submodule_content_once() {
    let fixture = Fixture::new();
    let source = fixture.root.join("projects/api");
    fixture.git(
        "lib",
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            source.to_str().expect("UTF-8"),
            "module",
        ],
    );
    fixture.git("lib", &["commit", "-m", "add module"]);
    fixture.git("lib", &["config", "diff.ignoreSubmodules", "none"]);
    fixture.write("lib/module/untracked", "new\n");
    fixture.write("lib/untracked", "new\n");

    let (document, _) = fixture.document(&[]);
    assert_eq!(document["standalones"][0]["dirty"], 2);
}

#[test]
fn standalone_dirty_counts_distinct_staged_and_worktree_paths() {
    let fixture = Fixture::new();
    for name in ["both", "deleted", "renamed"] {
        fixture.write(&format!("lib/{name}"), "original\n");
    }
    fixture.git("lib", &["add", "."]);
    fixture.git("lib", &["commit", "-m", "tracked files"]);
    fixture.write("lib/both", "staged\n");
    fixture.git("lib", &["add", "both"]);
    fixture.write("lib/both", "unstaged\n");
    fs::remove_file(fixture.root.join("lib/deleted")).expect("delete tracked file");
    fixture.git("lib", &["mv", "renamed", "new-name"]);
    fixture.write("lib/untracked", "new\n");

    let (document, _) = fixture.document(&[]);
    assert_eq!(document["standalones"][0]["dirty"], 4);
}

/// The row of the worktree of `repo` in the environment `env`.
fn row<'d>(document: &'d Value, env: &str, repo: &str) -> &'d Value {
    document["environments"]
        .as_array()
        .expect("environments")
        .iter()
        .find(|found| found["name"] == env)
        .and_then(|found| found["worktrees"].as_array())
        .and_then(|rows| rows.iter().find(|row| row["repo"] == repo))
        .expect("a row")
}

#[track_caller]
fn assert_exit(ended: &Ended, code: u8) {
    assert!(
        matches!(
            ended.termination,
            Termination::Success | Termination::Reported
        ),
        "{:?}: {}",
        ended.termination,
        ended.stderr
    );
    assert_eq!(ended.termination.exit_code(), code, "{}", ended.stdout);
}

#[test]
fn the_document_of_a_clean_workspace_validates() {
    let fixture = Fixture::new();

    let (document, ended) = fixture.document(&[]);

    assert_exit(&ended, 0);
    assert_eq!(ended.stderr, "");
    assert_eq!(document["environments"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        ended.announced,
        Some(vec!["ws".to_owned(), "status".to_owned()])
    );
}

#[test]
fn the_document_of_an_unborn_and_of_a_detached_worktree_validates() {
    let fixture = Fixture::new();
    fixture.git("beta/web", &["checkout", "--quiet", "--orphan", "fresh"]);
    fixture.git("beta/web", &["rm", "--quiet", "-r", "--force", "."]);
    fixture.git("alpha/api", &["checkout", "--quiet", "--detach"]);

    let (document, _) = fixture.document(&[]);

    let unborn = row(&document, "beta", "web");
    assert_eq!(unborn["branch"], "fresh");
    assert_eq!(
        (&unborn["ahead"], &unborn["behind"]),
        (&json!(0), &json!(0))
    );
    assert_eq!(unborn["last_commit_subject"], Value::Null);
    assert_eq!(row(&document, "alpha", "api")["branch"], Value::Null);
}

#[test]
fn the_document_of_a_dirty_worktree_an_orphan_and_a_pin_validates() {
    let fixture = Fixture::new();
    fixture.write(".winter/config.toml", &format!("{CONFIG}ref = \"main\"\n"));
    fixture.write("alpha/api/new", "new\n");
    fixture.clone_remote("api", "projects/ghost");

    let (document, ended) = fixture.document(&[]);

    assert_exit(&ended, 1);
    assert_eq!(row(&document, "alpha", "api")["untracked"], 1);
    let workspace = &document["workspace"];
    assert_eq!(workspace["orphans"][0]["kind"], "project_clone");
    assert_eq!(workspace["drift_undeclared"], json!(["ghost"]));
    assert_eq!(workspace["standalone_pins"][0]["name"], "lib");
}

#[test]
fn the_text_marks_a_detached_worktree() {
    let fixture = Fixture::new();
    fixture.git("alpha/api", &["checkout", "--quiet", "--detach"]);

    let ended = fixture.status(&[]);

    assert_exit(&ended, 0);
    let alpha = ended
        .stdout
        .split("Env: beta")
        .next()
        .expect("the first section");
    assert!(alpha.starts_with("Env: alpha\n"), "{}", ended.stdout);
    assert!(
        alpha
            .lines()
            .any(|line| line.starts_with("api ") && line.contains("(detached)")),
        "{}",
        ended.stdout
    );
}

#[test]
fn a_worktree_on_another_branch_than_its_environment_is_a_row_with_that_branch() {
    let fixture = Fixture::new();
    fixture.git("beta/api", &["checkout", "--quiet", "-b", "parked"]);

    let (document, _) = fixture.document(&[]);

    assert_eq!(row(&document, "beta", "api")["branch"], "parked");
}

#[test]
fn a_clean_pushed_workspace_exits_zero_and_a_dirty_worktree_one() {
    let fixture = Fixture::new();
    fixture.track_everything();

    let clean = fixture.status(&[]);
    fixture.write("alpha/api/new", "new\n");
    let dirty = fixture.status(&[]);

    clean.assert_success("clean");
    assert_exit(&dirty, 1);
}

#[test]
fn an_environment_that_is_unknown_or_no_name_is_the_collection_error_with_and_without_a_fetch() {
    let fixture = Fixture::new();
    let cases: [(&[&str], &str); 5] = [
        (&["nope"], "nope"),
        (&["nope", "--fetch"], "nope"),
        (&["nope", "--fetch", "--json"], "nope"),
        (&["projects/x"], "projects"),
        (&["projects/x", "--fetch"], "projects"),
    ];

    for (args, named) in cases {
        let ended = fixture.status(args);

        match &ended.termination {
            Termination::StatusCollection(error) => {
                assert!(error.to_string().contains(named), "{args:?}: {error}");
            }
            other => panic!("{args:?}: {other:?}"),
        }
        assert_eq!(ended.termination.exit_code(), 2, "{args:?}");
        assert_eq!(ended.stdout, "", "{args:?}");
    }
}

#[test]
fn patterns_leave_the_source_checkouts_and_the_orphans_out_of_the_exit_code() {
    let fixture = Fixture::new();
    fixture.clone_remote("api", "projects/ghost");
    fixture.write("projects/web/stray", "stray\n");

    let scoped = fixture.status(&["beta"]);
    let unscoped = fixture.status(&[]);

    assert_exit(&scoped, 0);
    assert_exit(&unscoped, 1);
}

/// Moves the remote of `api` away, so that a fetch of it fails.
fn lose_api_remote(fixture: &Fixture) {
    let remotes = fixture.tree.root().join("remotes");
    fs::rename(remotes.join("api.git"), remotes.join("api.gone")).expect("a rename");
}

#[test]
fn a_fetch_that_fails_is_reported_beside_the_status() {
    let fixture = Fixture::new();
    lose_api_remote(&fixture);

    let ended = fixture.status(&["--fetch"]);

    assert_exit(&ended, 1);
    assert!(
        ended.stderr.contains("[project/api] error:"),
        "{}",
        ended.stderr
    );
    assert!(
        ended.stderr.contains("✗ fetch had errors"),
        "{}",
        ended.stderr
    );
    assert!(
        ended
            .stdout
            .starts_with("→ fetching\n[project/web] up to date\nEnv: alpha\n"),
        "{}",
        ended.stdout
    );
}

#[test]
fn a_json_fetch_writes_its_events_and_then_the_document() {
    let fixture = Fixture::new();
    lose_api_remote(&fixture);

    let ended = fixture.status(&["--fetch", "--json"]);

    assert_exit(&ended, 1);
    let mut lines: Vec<Value> = ended
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("a JSON line"))
        .collect();
    let document = lines.pop().expect("a document");
    assert_valid(&document);
    let types: Vec<&str> = lines
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert_eq!(
        types,
        [
            "fetch_started",
            "repo_fetched",
            "repo_fetched",
            "fetch_completed"
        ]
    );
    let failed: Vec<&Value> = lines
        .iter()
        .filter(|event| event["success"] == false && event["type"] == "repo_fetched")
        .map(|event| &event["repo"])
        .collect();
    assert_eq!(failed, [&json!("api")]);
}

#[test]
fn nothing_is_fetched_without_the_option() {
    let fixture = Fixture::new();
    stand_in_git::record(&fixture.tree, "");
    let fetches = || {
        stand_in_git::calls(&fixture.tree, &fixture.root)
            .into_iter()
            .filter(|(_, args)| args.starts_with("fetch"))
            .count()
    };

    assert_exit(&fixture.status(&[]), 0);
    assert_exit(&fixture.status(&["--json"]), 0);
    assert_eq!(fetches(), 0);
    assert_exit(&fixture.status(&["--fetch"]), 0);
    assert_eq!(fetches(), 2);
}

#[test]
fn a_configuration_that_does_not_parse_is_the_configuration_error() {
    let fixture = Fixture::new();
    fixture.write(".winter/config.toml", "not toml [");

    for args in [&[][..], &["--fetch"], &["--json"]] {
        let ended = fixture.status(args);

        assert!(
            matches!(ended.termination, Termination::Config(_)),
            "{args:?}: {:?}",
            ended.termination
        );
        assert_eq!(ended.termination.exit_code(), 1, "{args:?}");
        assert_eq!(ended.stdout, "", "{args:?}");
    }
}

#[test]
fn a_state_registry_that_does_not_parse_is_a_collection_error_and_under_a_fetch_a_configuration_error()
 {
    let fixture = Fixture::new();
    fixture.write(".winter/state.toml", "[[");

    let plain = fixture.status(&[]);
    let fetching = fixture.status(&["--fetch"]);

    assert!(
        matches!(plain.termination, Termination::StatusCollection(_)),
        "{:?}",
        plain.termination
    );
    assert!(
        matches!(fetching.termination, Termination::Config(_)),
        "{:?}",
        fetching.termination
    );
    assert_eq!((plain.stdout.as_str(), fetching.stdout.as_str()), ("", ""));
}

/// A stdout that refuses every write, counting the writes it is asked for.
struct Refusing(usize);

impl Write for Refusing {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        self.0 += 1;
        Err(io::Error::other("the handle refuses the write"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_refused_event_ends_the_run_with_no_document() {
    let fixture = Fixture::new();
    let mut stdout = Refusing(0);

    let ended = fixture
        .invocation(&["--fetch", "--json"])
        .run_with_stdout(&mut stdout);

    assert!(
        matches!(ended.termination, Termination::Internal(_)),
        "{:?}",
        ended.termination
    );
    assert_eq!(stdout.0, 1);
}

/// A workspace of the environments given, with the projects `api`, declared nested, and `web`. Each
/// worktree of `api` ignores `.winter/`, where its nested workspace keeps its configuration, and a stand-in
/// `winter` notes each start and writes the document the test left for the directory it is started in.
struct Nested {
    tree: TempTree,
    root: PathBuf,
}

const NESTED_CONFIG: &str = "main_branch = \"main\"\nenv_aliases = [\"alpha\", \"beta\"]\n\n\
    [[project_repository]]\nname = \"api\"\nnested = true\n\n\
    [[project_repository]]\nname = \"web\"\n";

impl Nested {
    fn new(envs: &[&str]) -> Self {
        let tree = TempTree::new().expect("an isolated tree");
        let root = WorkspaceBuilder::new(&tree)
            .config(NESTED_CONFIG)
            .seeded_project("api", envs)
            .seeded_project("web", envs)
            .build()
            .expect("a workspace")
            .root;
        let info = root.join("projects/api/.git/info");
        fs::create_dir_all(&info).expect("a directory");
        fs::write(info.join("exclude"), ".winter/\n").expect("an exclude");
        let script = format!(
            "#!/bin/sh\npwd -P >>'{}'\ncat .winter/document\n",
            tree.root().join("calls/winter").display()
        );
        tree.executable(&tree.root().join("bin/winter"), &script)
            .expect("a stand-in winter");
        Self { tree, root }
    }

    /// Makes the worktree of `api` in `env` a nested workspace whose status holds `environments`.
    fn child(&self, env: &str, environments: Value) {
        let child = self.root.join(env).join("api");
        let document = json!({
            "schema_version": 1,
            "workspace": {"root_path": child},
            "environments": environments,
            "projects": [],
            "standalones": [],
        });
        fs::create_dir_all(child.join(".winter")).expect("the child");
        fs::write(child.join(".winter/config.toml"), "").expect("the child's config");
        fs::write(child.join(".winter/document"), document.to_string()).expect("the document");
    }

    fn status(&self, args: &[&str]) -> Ended {
        InProcess::new(&[&["ws", "status"], args].concat())
            .cwd(&self.root)
            .pinned(&self.tree.env())
            .run()
    }

    /// The document of a `--json` run, once it is valid, and its ending.
    #[track_caller]
    fn document(&self) -> (Value, Ended) {
        let ended = self.status(&["--json"]);
        let document = serde_json::from_str(&ended.stdout)
            .unwrap_or_else(|error| panic!("{error}: {:?}: {:?}", ended.stdout, ended.termination));
        assert_valid(&document);
        (document, ended)
    }

    /// The directory of each start of the stand-in.
    fn starts(&self) -> Vec<String> {
        fs::read_to_string(self.tree.root().join("calls/winter"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn path(&self, relative: &str) -> String {
        self.root.join(relative).display().to_string()
    }
}

/// A worktree row of a child's document, changed by `changes`.
fn child_row(changes: Value) -> Value {
    let mut row =
        json!({"repo": "app", "dirty": 0, "ahead": 0, "tracking_ahead": 0, "upstream": null});
    for (name, value) in changes.as_object().expect("an object of changes") {
        row[name] = value.clone();
    }
    row
}

/// The `<env>/<repo>` of each row of `document` that has the `nested` member.
fn rows_with_nested(document: &Value) -> Vec<String> {
    let environments = document["environments"].as_array().expect("environments");
    environments
        .iter()
        .flat_map(|env| {
            let rows = env["worktrees"].as_array().expect("worktrees");
            rows.iter()
                .filter(|row| row.get("nested").is_some())
                .map(move |row| {
                    format!(
                        "{}/{}",
                        env["name"].as_str().expect("a name"),
                        row["repo"].as_str().expect("a repo")
                    )
                })
        })
        .collect()
}

#[test]
fn a_nested_worktree_has_what_its_workspace_holds_and_a_dirty_one_exits_one() {
    let fixture = Nested::new(&["alpha"]);
    fixture.child(
        "alpha",
        json!([
            {"name": "one", "worktrees": [child_row(json!({"dirty": 1}))]},
            {"name": "two", "worktrees": [child_row(json!({}))]},
        ]),
    );

    let (document, ended) = fixture.document();

    assert_eq!(
        row(&document, "alpha", "api")["nested"],
        json!({"env_count": 2, "dirty": true, "unpushed": false, "error": null})
    );
    assert_eq!(rows_with_nested(&document), ["alpha/api"]);
    assert_exit(&ended, 1);
    assert_eq!(fixture.starts(), [fixture.path("alpha/api")]);
    let text = fixture.status(&[]);
    assert!(
        text.stdout
            .lines()
            .any(|line| line == "  api (nested): 2 envs, dirty"),
        "{}",
        text.stdout
    );
}

#[test]
fn a_nested_workspace_without_a_config_is_unreadable_on_its_row_alone_and_exits_one() {
    let fixture = Nested::new(&["alpha", "beta"]);
    fixture.child("beta", json!([]));
    let child = fixture.path("alpha/api");
    let message = format!(
        "nested workspace at {child} has no .winter/config.toml; refusing to run winter there"
    );

    let (document, ended) = fixture.document();

    assert_eq!(
        row(&document, "alpha", "api")["nested"],
        json!({
            "env_count": null, "dirty": false, "unpushed": false,
            "error": format!("{message}\n  cwd: {child}"),
        })
    );
    assert_eq!(
        row(&document, "beta", "api")["nested"],
        json!({"env_count": 0, "dirty": false, "unpushed": false, "error": null})
    );
    row(&document, "alpha", "web");
    row(&document, "beta", "web");
    assert_exit(&ended, 1);
    let text = fixture.status(&["alpha/api"]);
    assert_exit(&text, 1);
    let line = format!("  api (nested): unreadable \u{2014} {message}");
    assert!(
        text.stdout.lines().any(|found| found == line),
        "{}",
        text.stdout
    );
}

#[test]
fn unpushed_work_in_a_nested_workspace_is_told_and_exits_zero() {
    let fixture = Nested::new(&["alpha"]);
    fixture.child(
        "alpha",
        json!([{"name": "one", "worktrees": [child_row(json!({"ahead": 1}))]}]),
    );

    let (document, ended) = fixture.document();

    assert_eq!(
        row(&document, "alpha", "api")["nested"],
        json!({"env_count": 1, "dirty": false, "unpushed": true, "error": null})
    );
    assert_exit(&ended, 0);
}

#[test]
fn a_nested_project_whose_worktree_is_absent_is_not_read() {
    let fixture = Nested::new(&["alpha"]);
    fs::remove_dir_all(fixture.root.join("alpha/api")).expect("the worktree removed");

    let ended = fixture.status(&["--json"]);

    let document: Value = serde_json::from_str(&ended.stdout).expect("a document");
    assert_valid(&document);
    row(&document, "alpha", "web");
    assert_eq!(rows_with_nested(&document), Vec::<String>::new());
    assert_eq!(fixture.starts(), Vec::<String>::new());
}
