//! `ws init <env>` through its public command, with isolated repositories and pinned children.
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;

use serde_json::{Value, json};
use winter_workspace_core::Termination;
use winter_workspace_test_support::{CommitSpec, Git, TempTree, WorkspaceBuilder, snapshot};

#[path = "support/in_process.rs"]
mod in_process;
use in_process::{Ended, InProcess};

const EXCLUDE: &str = ".git/info/exclude";
const STATE: &str = ".winter/state.toml";

/// A `[[project_repository]]` entry of the project `name` with the keys `keys`.
fn project(name: &str, keys: &str) -> String {
    format!(
        "[[project_repository]]\nname = '{name}'\nurl = 'https://fixture.invalid/{name}.git'\n{keys}"
    )
}

fn setup(name: &str) -> String {
    project(
        name,
        "cmd = [\"printf 'setup\\n'; printf 'setup\\n' >> runs\"]\n",
    )
}

/// A workspace that is a repository, whose configuration is `config`, with the source checkout of each of
/// `sources`.
fn fixture(config: &str, sources: &[&str]) -> TempTree {
    let tree = TempTree::new().expect("isolated tree");
    let mut builder = WorkspaceBuilder::new(&tree)
        .config(config)
        .root_repository("");
    for name in sources {
        let seed = CommitSpec {
            message: "seed".into(),
            files: vec![("README".into(), b"fixture\n".to_vec())],
            ..CommitSpec::default()
        };
        builder = builder.remote(name, vec![seed]).project(name);
    }
    builder.build().expect("workspace");
    tree
}

fn invocation(tree: &TempTree, args: &[&str]) -> InProcess {
    InProcess::new(args)
        .cwd(&tree.workspace_dir())
        .pinned(&tree.env())
}

fn init(tree: &TempTree, name: &str) -> Ended {
    invocation(tree, &["ws", "init", name, "--json"]).run()
}

fn of<'a>(events: &'a [Value], repo: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|event| event["repo"] == repo)
        .collect()
}

/// The kind of each event of `repo`: the action of a `repo_action`, the type of any other.
fn kinds(events: &[Value], repo: &str) -> Vec<String> {
    of(events, repo)
        .iter()
        .map(|event| {
            let kind = event.get("action").unwrap_or(&event["type"]);
            kind.as_str().expect("a kind").to_owned()
        })
        .collect()
}

fn errors<'a>(events: &'a [Value], repo: &str) -> Vec<&'a str> {
    of(events, repo)
        .iter()
        .filter(|event| event["type"] == "repo_error")
        .map(|event| event["error"].as_str().expect("an error"))
        .collect()
}

fn completed(events: &[Value], target: &str, success: bool) {
    assert_eq!(
        events.first(),
        Some(&json!({"type": "target_started", "target": target}))
    );
    assert_eq!(
        events.last(),
        Some(&json!({"type": "target_completed", "target": target, "success": success})),
        "{events:?}"
    );
}

fn path(tree: &TempTree, relative: &str) -> PathBuf {
    tree.workspace_dir().join(relative)
}

fn read(tree: &TempTree, relative: &str) -> String {
    fs::read_to_string(path(tree, relative)).expect("fixture file")
}

fn state(tree: &TempTree, content: &str) {
    fs::write(path(tree, STATE), content).expect("a state file");
}

fn git(tree: &TempTree, relative: &str, args: &[&str]) -> String {
    Git::new(tree)
        .expect("git")
        .run(&path(tree, relative), args)
        .expect("fixture git")
        .trim()
        .to_owned()
}

/// The worktree of `name` in `alpha`, on the new branch `alpha`, made without the library.
fn add_worktree(tree: &TempTree, name: &str) {
    Git::new(tree)
        .expect("git")
        .add_worktree(
            &path(tree, &format!("projects/{name}")),
            &path(tree, &format!("alpha/{name}")),
            "alpha",
            "main",
        )
        .expect("a worktree");
}

/// Makes the branch `alpha` of the source checkout of `name` track `origin/<branch>`.
fn track(tree: &TempTree, name: &str, branch: &str) {
    let source = format!("projects/{name}");
    git(tree, &source, &["config", "branch.alpha.remote", "origin"]);
    let merge = format!("refs/heads/{branch}");
    git(tree, &source, &["config", "branch.alpha.merge", &merge]);
}

/// Puts `script` before the host's git on the pinned `PATH`; `$PATH` in it no longer holds the stand-in.
fn stand_in_git(tree: &TempTree, script: &str) {
    let stub = tree.root().join("bin/git");
    let text = format!("#!/bin/sh\nPATH=${{PATH#*:}}\nexport PATH\n{script}\n");
    fs::write(&stub, text).expect("a stand-in git");
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("an executable");
}

#[test]
fn an_environment_is_created_and_a_repeat_only_reruns_its_commands() {
    let tree = fixture(&[setup("api"), setup("web")].concat(), &["api", "web"]);

    let first = init(&tree, "alpha");
    assert_eq!(first.announced, Some(vec!["ws".into(), "init".into()]));
    let rows = first.events(0, "ws init <env>");

    completed(&rows, "alpha", true);
    assert_eq!(
        rows[1],
        json!({
            "type": "repo_action", "repo": "winter", "location": path(&tree, EXCLUDE),
            "action": "workspace_excludes_updated", "detail": "/alpha/",
        })
    );
    for name in ["api", "web"] {
        assert_eq!(
            kinds(&rows, name),
            [
                "worktree_created",
                "cmd_started",
                "cmd_output_line",
                "cmd_completed"
            ],
        );
        let location = format!("alpha/{name}");
        assert_eq!(
            of(&rows, name)[0]["location"],
            json!(path(&tree, &location))
        );
        assert_eq!(
            git(&tree, &location, &["symbolic-ref", "--short", "HEAD"]),
            "alpha"
        );
    }
    assert_eq!(rows.len(), 11, "{rows:?}");
    assert!(read(&tree, STATE).contains("[env_index]\nalpha = 1\n"));
    let exclude = read(&tree, EXCLUDE);
    assert!(
        exclude.contains("# >>> winter-dir/alpha (managed by winter)\n/alpha/\n"),
        "{exclude}"
    );
    let metadata = fs::metadata(path(&tree, EXCLUDE)).expect("exclude metadata");

    let again = init(&tree, "alpha").events(0, "ws init <env>");

    completed(&again, "alpha", true);
    assert_eq!(again.len(), 10, "{again:?}");
    for name in ["api", "web"] {
        assert_eq!(
            kinds(&again, name),
            ["exists", "cmd_started", "cmd_output_line", "cmd_completed"],
        );
        assert_eq!(read(&tree, &format!("alpha/{name}/runs")), "setup\nsetup\n");
    }
    let after = fs::metadata(path(&tree, EXCLUDE)).expect("exclude metadata");
    assert_eq!(
        (after.ino(), after.mtime(), after.mtime_nsec()),
        (metadata.ino(), metadata.mtime(), metadata.mtime_nsec())
    );
}

#[test]
fn text_rows_name_the_target_and_each_step() {
    let tree = fixture(&setup("api"), &["api"]);

    let ended = invocation(&tree, &["ws", "init", "alpha"]).run();

    assert!(matches!(ended.termination, Termination::Success));
    assert_eq!(ended.stderr, "");
    assert_eq!(
        ended.stdout,
        format!(
            "→ alpha\n[winter] workspace excludes updated: /alpha/\n[api] worktree created at {}\n\
             [api] $ printf 'setup\n'; printf 'setup\n' >> runs\n[api] setup\n✓ alpha done\n",
            path(&tree, "alpha/api").display()
        )
    );
}

#[test]
fn a_refused_name_writes_nothing_and_starts_no_git() {
    let tree = fixture(&setup("api"), &["api"]);
    let record = tree.root().join("calls/git");
    stand_in_git(
        &tree,
        &format!("echo \"$@\" >> '{}'\nexec git \"$@\"", record.display()),
    );
    let before = snapshot(&tree.workspace_dir());

    for name in ["projects", ".", "a/b", ".hidden"] {
        let ended = init(&tree, name);

        assert!(
            matches!(ended.termination, Termination::Command(_)),
            "{name}: {:?}",
            ended.termination
        );
        assert_eq!(ended.wrote_nothing(1, name).exit_code(), 1);
        assert_eq!(snapshot(&tree.workspace_dir()), before, "{name}");
    }

    assert!(!record.exists(), "git was started");
}

#[test]
fn the_workspace_scope_is_refused_before_anything_is_read() {
    // A configuration that does not parse would be the ending of any run that read it.
    let tree = fixture(&setup("api"), &[]);
    fs::write(path(&tree, ".winter/config.toml"), "invalid = [").expect("a configuration");
    let before = snapshot(&tree.workspace_dir());

    let ended = init(&tree, "workspace");

    assert_eq!(ended.stdout, "");
    assert_eq!(ended.termination.exit_code(), 1);
    let diagnostic = ended.termination.diagnostic().expect("a diagnostic");
    assert!(
        diagnostic.contains(
            "'workspace' is a reserved service scope and cannot be used as a feature environment name"
        ),
        "{diagnostic}"
    );
    assert_eq!(snapshot(&tree.workspace_dir()), before);
}

#[test]
fn a_full_band_creates_nothing() {
    let config = format!(
        "env_aliases = ['one']\nenvs_per_workspace = 4\n{}",
        setup("api")
    );
    let tree = fixture(&config, &["api"]);
    state(&tree, "[env_index]\na = 3\nb = 4\n");

    let rows = init(&tree, "beta").events(1, "ws init <env>");

    completed(&rows, "beta", false);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(
        errors(&rows, "beta"),
        ["cannot allocate an index for env beta: all 2 slots of the hash band 3..4 are occupied"]
    );
    assert!(!path(&tree, "beta").exists());
    assert_eq!(read(&tree, STATE), "[env_index]\na = 3\nb = 4\n");
}

/// A stdout that looks at the state file when the row of a moved index arrives, and can refuse that row.
struct AtTheMove {
    state: PathBuf,
    seen: Option<String>,
    refuse: bool,
    written: Vec<u8>,
}

impl Write for AtTheMove {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.written.extend_from_slice(bytes);
        if self.seen.is_none() && String::from_utf8_lossy(&self.written).contains("index_moved") {
            self.seen = Some(fs::read_to_string(&self.state)?);
            if self.refuse {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_moved_alias_is_reported_before_the_state_file_changes() {
    const OFF: &str = "[env_index]\nalpha = 30\n";
    for refuse in [false, true] {
        let tree = fixture(&setup("api"), &["api"]);
        state(&tree, OFF);
        let mut output = AtTheMove {
            state: path(&tree, STATE),
            seen: None,
            refuse,
            written: Vec::new(),
        };

        let mut ended =
            invocation(&tree, &["ws", "init", "alpha", "--json"]).run_with_stdout(&mut output);

        assert_eq!(output.seen.as_deref(), Some(OFF), "refuse = {refuse}");
        assert_eq!(read(&tree, STATE), "[env_index]\nalpha = 1\n");
        if refuse {
            assert!(
                matches!(ended.termination, Termination::BrokenPipe),
                "{:?}",
                ended.termination
            );
            assert!(!path(&tree, "alpha").exists());
            continue;
        }
        ended.stdout = String::from_utf8(output.written).expect("UTF-8 events");
        let rows = ended.events(0, "ws init <env>");
        assert_eq!(
            rows[1],
            json!({
                "type": "repo_action", "repo": "alpha", "location": path(&tree, STATE),
                "action": "index_moved", "detail": "30 -> 1",
            })
        );
        assert_eq!(kinds(&rows, "api")[0], "worktree_created");
    }
}

#[test]
fn a_state_file_that_does_not_parse_ends_the_run_with_nothing_created() {
    let tree = fixture(&setup("api"), &["api"]);
    state(&tree, "[env_index\n");
    let before = snapshot(&tree.workspace_dir());

    let ended = init(&tree, "alpha");

    assert!(
        matches!(ended.termination, Termination::Config(_)),
        "{:?}",
        ended.termination
    );
    assert_eq!(ended.stdout, "");
    assert_eq!(ended.termination.exit_code(), 1);
    assert_eq!(snapshot(&tree.workspace_dir()), before);
}

#[test]
fn a_missing_source_checkout_fails_that_project_alone() {
    let tree = fixture(&[setup("api"), setup("web")].concat(), &["web"]);

    let rows = init(&tree, "alpha").events(1, "ws init <env>");

    completed(&rows, "alpha", false);
    assert_eq!(
        errors(&rows, "api"),
        [format!(
            "source checkout missing at {}. Run `winter ws init` first.",
            path(&tree, "projects/api").display()
        )]
    );
    assert_eq!(of(&rows, "api").len(), 1);
    assert!(!path(&tree, "alpha/api").exists());
    assert_eq!(kinds(&rows, "web")[0], "worktree_created");
    assert_eq!(read(&tree, "alpha/web/runs"), "setup\n");
}

#[test]
fn a_directory_that_cannot_be_made_fails_the_target_and_keeps_the_index() {
    let tree = fixture(&setup("api"), &["api"]);
    fs::write(path(&tree, "alpha"), "a file\n").expect("a file where the directory goes");

    let rows = init(&tree, "alpha").events(1, "ws init <env>");

    completed(&rows, "alpha", false);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(errors(&rows, "alpha").len(), 1);
    assert!(read(&tree, STATE).contains("alpha = 1"));
    // Nothing was written to the exclude file, which may not exist.
    let exclude = fs::read_to_string(path(&tree, EXCLUDE)).unwrap_or_default();
    assert!(!exclude.contains("/alpha/"), "{exclude}");
}

fn three() -> String {
    ["api", "web", "docs"]
        .map(|name| project(name, ""))
        .concat()
}

#[test]
fn the_upstream_the_siblings_agree_on_is_inferred() {
    let tree = fixture(&three(), &["api", "web", "docs"]);
    for name in ["api", "web"] {
        add_worktree(&tree, name);
        track(&tree, name, "feature");
    }

    let rows = init(&tree, "alpha").events(0, "ws init <env>");

    assert_eq!(
        kinds(&rows, "docs"),
        ["worktree_created", "upstream_inferred"]
    );
    assert_eq!(of(&rows, "docs")[1]["detail"], "origin/feature");
    assert_eq!(
        git(
            &tree,
            "projects/docs",
            &["config", "--get", "branch.alpha.merge"]
        ),
        "refs/heads/feature"
    );
}

#[test]
fn siblings_that_disagree_infer_nothing() {
    let tree = fixture(&three(), &["api", "web", "docs"]);
    for (name, branch) in [("api", "one"), ("web", "two")] {
        add_worktree(&tree, name);
        track(&tree, name, branch);
    }

    let rows = init(&tree, "alpha").events(0, "ws init <env>");

    assert_eq!(kinds(&rows, "docs"), ["worktree_created"]);
}

#[test]
fn neither_a_worktree_of_this_run_nor_a_pinned_one_votes() {
    let config = [
        project("api", ""),
        project("web", "pinned = true\n"),
        project("docs", ""),
    ];
    let tree = fixture(&config.concat(), &["api", "web", "docs"]);
    // A branch kept from earlier, with tracking, whose worktree this run adds.
    git(&tree, "projects/api", &["branch", "alpha", "main"]);
    track(&tree, "api", "reused");
    add_worktree(&tree, "web");
    track(&tree, "web", "pinned");

    let rows = init(&tree, "alpha").events(0, "ws init <env>");

    assert_eq!(kinds(&rows, "api"), ["worktree_created"]);
    assert_eq!(kinds(&rows, "docs"), ["worktree_created"]);
}

#[test]
fn what_is_no_worktree_of_the_project_has_no_vote() {
    for foreign in [false, true] {
        let tree = fixture(&three(), &["api", "web", "docs"]);
        // The enclosing repository answers git in a plain directory, and its branch has an upstream.
        let branch = git(&tree, "", &["symbolic-ref", "--short", "HEAD"]);
        let key = |name: &str| format!("branch.{branch}.{name}");
        git(&tree, "", &["config", &key("remote"), "."]);
        git(&tree, "", &["config", &key("merge"), "refs/heads/side"]);
        fs::create_dir_all(path(&tree, "alpha/api")).expect("a plain directory");
        if foreign {
            // A repository of its own, whose branch has an upstream too.
            git(&tree, "alpha/api", &["init", "-b", "own"]);
            git(&tree, "alpha/api", &["config", "branch.own.remote", "."]);
            git(
                &tree,
                "alpha/api",
                &["config", "branch.own.merge", "refs/heads/side"],
            );
        }

        let rows = init(&tree, "alpha").events(1, "ws init <env>");

        assert_eq!(kinds(&rows, "api"), ["repo_error"], "foreign = {foreign}");
        for name in ["web", "docs"] {
            assert_eq!(
                kinds(&rows, name),
                ["worktree_created"],
                "foreign = {foreign}"
            );
        }
    }
}

#[test]
fn a_sibling_whose_tracking_cannot_be_read_fails_the_target_and_stops_nothing() {
    let tree = fixture(&three(), &["api", "web", "docs"]);
    for name in ["api", "web"] {
        add_worktree(&tree, name);
        track(&tree, name, "feature");
    }
    // The first read of the branch of `api`, the one inference makes, fails.
    let failed = tree.root().join("calls/failed");
    stand_in_git(
        &tree,
        &format!(
            "case \"$1 $PWD\" in\n\"symbolic-ref \"*/alpha/api)\n  if [ ! -f '{failed}' ]; then\n    \
             : > '{failed}'; echo 'fatal: unreadable' >&2; exit 128\n  fi;;\nesac\nexec git \"$@\"",
            failed = failed.display()
        ),
    );

    let rows = init(&tree, "alpha").events(1, "ws init <env>");

    completed(&rows, "alpha", false);
    let failures = errors(&rows, "api");
    assert_eq!(failures.len(), 1, "{rows:?}");
    assert!(failures[0].contains("fatal: unreadable"), "{failures:?}");
    assert_eq!(kinds(&rows, "api"), ["repo_error", "exists"]);
    assert_eq!(kinds(&rows, "web"), ["exists"]);
    // The sibling that could be read is the only vote.
    assert_eq!(
        kinds(&rows, "docs"),
        ["worktree_created", "upstream_inferred"]
    );
}
