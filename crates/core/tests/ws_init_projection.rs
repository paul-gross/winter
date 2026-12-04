//! Projection of extension skills and retraction of opted-out ones by bare `ws init`, through its public command,
//! over fixture remotes.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use serde_json::Value;
use winter_workspace_test_support::{CommitSpec, TempTree, WorkspaceBuilder};

#[path = "support/in_process.rs"]
mod in_process;
use in_process::{Ended, InProcess};

const CONFIG: &str = ".winter/config.toml";
const SKILL: &[u8] = b"---\ndescription: d\n---\nbody\n";
const SKILL_DIRS: [&str; 3] = [".claude/skills", ".codex/skills", ".opencode/skill"];
const AGENT_DIRS: [&str; 3] = [".claude/agents", ".codex/agents", ".opencode/agent"];

/// A repository: its name, the extra lines of its configuration entry, and its files, each a path and its bytes.
struct Repo<'a> {
    name: &'a str,
    entry: &'a str,
    files: Vec<(&'a str, &'a [u8])>,
}

fn repo<'a>(name: &'a str, files: Vec<(&'a str, &'a [u8])>) -> Repo<'a> {
    Repo {
        name,
        entry: "",
        files,
    }
}

/// The repository `name` holding the manifest `manifest` and a skill file at each path of `skills`.
fn kit<'a>(name: &'a str, manifest: &'a [u8], skills: &[&'a str]) -> Repo<'a> {
    let mut files = vec![("winter-ext.toml", manifest)];
    for skill in skills {
        files.push((skill, SKILL));
    }
    repo(name, files)
}

/// The configuration of `standalones` and `projects` under the top-level keys of `head`.
fn config(head: &str, standalones: &[Repo<'_>], projects: &[Repo<'_>]) -> String {
    let mut text = head.to_owned();
    for (table, repos) in [
        ("standalone_repository", standalones),
        ("project_repository", projects),
    ] {
        for repo in repos {
            let name = repo.name;
            text.push_str(&format!(
                "[[{table}]]\nname = '{name}'\nurl = 'https://fixture.invalid/{name}.git'\n{}",
                repo.entry
            ));
        }
    }
    text
}

/// A git root that declares `standalones` and `projects` under `head`, each cloning a fixture remote of its files.
fn fixture(head: &str, standalones: &[Repo<'_>], projects: &[Repo<'_>]) -> TempTree {
    let tree = TempTree::new().expect("isolated tree");
    let mut builder = WorkspaceBuilder::new(&tree).config(&config(head, standalones, projects));
    for repo in standalones.iter().chain(projects) {
        let mut files: Vec<(String, Vec<u8>)> = repo
            .files
            .iter()
            .map(|(path, bytes)| ((*path).to_owned(), bytes.to_vec()))
            .collect();
        files.push(("README".into(), b"fixture\n".to_vec()));
        builder = builder.remote(
            repo.name,
            vec![CommitSpec {
                message: "seed".into(),
                files,
                ..CommitSpec::default()
            }],
        );
    }
    builder.root_repository("").build().expect("workspace");
    tree
}

fn run(tree: &TempTree) -> Ended {
    InProcess::new(&["ws", "init", "--json"])
        .cwd(&tree.workspace_dir())
        .pinned(&tree.env())
        .run()
}

fn path(tree: &TempTree, relative: &str) -> PathBuf {
    tree.workspace_dir().join(relative)
}

fn write(tree: &TempTree, relative: &str, content: &[u8]) {
    let path = path(tree, relative);
    fs::create_dir_all(path.parent().expect("a parent")).expect("fixture directory");
    fs::write(path, content).expect("fixture file");
}

fn reconfigure(tree: &TempTree, head: &str, standalones: &[Repo<'_>], projects: &[Repo<'_>]) {
    write(tree, CONFIG, config(head, standalones, projects).as_bytes());
}

/// Whether an entry, dangling link included, is at `relative`.
fn present(tree: &TempTree, relative: &str) -> bool {
    fs::symlink_metadata(path(tree, relative)).is_ok()
}

/// The skill entries `names` in every harness skill directory.
fn skill_entries(names: &[&str]) -> Vec<String> {
    SKILL_DIRS
        .iter()
        .flat_map(|dir| names.iter().map(move |name| format!("{dir}/{name}")))
        .collect()
}

#[track_caller]
fn assert_present(tree: &TempTree, entries: &[String], expected: bool) {
    for entry in entries {
        assert_eq!(present(tree, entry), expected, "{entry}");
    }
}

/// The events of a run, each line of stdout parsed as JSON.
fn rows(ended: &Ended) -> Vec<Value> {
    ended
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line:?}")))
        .collect()
}

/// The repo and location of each event of a `skill_*` or `agent_*` action.
fn harness_events(rows: &[Value]) -> Vec<(String, String, String)> {
    rows.iter()
        .filter(|e| {
            e["type"] == "repo_action"
                && e["action"]
                    .as_str()
                    .is_some_and(|a| a.starts_with("skill_") || a.starts_with("agent_"))
        })
        .map(|e| {
            (
                e["action"].as_str().unwrap_or_default().to_owned(),
                e["repo"].as_str().unwrap_or_default().to_owned(),
                e["location"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

/// The expected events of `action` by `repo` at each of `entries`.
fn events_at(
    tree: &TempTree,
    action: &str,
    repo: &str,
    entries: &[String],
) -> Vec<(String, String, String)> {
    entries
        .iter()
        .map(|entry| {
            (
                action.to_owned(),
                repo.to_owned(),
                path(tree, entry).display().to_string(),
            )
        })
        .collect()
}

fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort();
    items
}

fn repo_errors(rows: &[Value], repo: &str) -> usize {
    rows.iter()
        .filter(|e| e["type"] == "repo_error" && e["repo"] == repo)
        .count()
}

fn standalone_success(rows: &[Value]) -> Option<bool> {
    rows.iter()
        .find(|e| e["type"] == "target_completed" && e["target"] == "standalone/")
        .and_then(|e| e["success"].as_bool())
}

const KIT: &[u8] = b"prefix = \"kit\"\n";
const KIT_SKILLS: [&str; 2] = ["skills/a/SKILL.md", "skills/b/SKILL.md"];

fn kit_repo() -> Repo<'static> {
    kit("kit", KIT, &KIT_SKILLS)
}

/// The agent copies `kit-rev.md` placed in every harness agent directory, as a projection of `kit` leaves them.
fn agent_copies(tree: &TempTree) -> Vec<String> {
    let entries: Vec<String> = AGENT_DIRS
        .iter()
        .map(|dir| format!("{dir}/kit-rev.md"))
        .collect();
    for entry in &entries {
        write(tree, entry, b"agent copy\n");
    }
    entries
}

/// A workspace of `kit`, and of `others` beside it, run once and projected.
fn projected(others: Vec<Repo<'static>>) -> (TempTree, Vec<Repo<'static>>) {
    let mut standalones = vec![kit_repo()];
    standalones.extend(others);
    let tree = fixture("", &standalones, &[]);
    let rows = run(&tree).events(0, "the projecting run");
    assert_eq!(
        sorted(
            harness_events(&rows)
                .into_iter()
                .filter(|(_, repo, _)| repo == "kit")
                .collect()
        ),
        sorted(events_at(
            &tree,
            "skill_created",
            "kit",
            &skill_entries(&["kit-a", "kit-b"])
        ))
    );
    (tree, standalones)
}

fn opted_out(mut standalones: Vec<Repo<'static>>) -> Vec<Repo<'static>> {
    standalones[0].entry = "extension = false\n";
    standalones
}

#[test]
fn a_cloned_extension_s_skills_are_created_on_every_harness_and_a_repeat_emits_nothing() {
    let (tree, _) = projected(Vec::new());
    assert_present(&tree, &skill_entries(&["kit-a", "kit-b"]), true);
    assert_eq!(
        fs::read_link(path(&tree, ".claude/skills/kit-a")).expect("a link"),
        PathBuf::from("../../kit/skills/a")
    );

    let rows = run(&tree).events(0, "the repeat");
    assert_eq!(harness_events(&rows), []);
}

#[test]
fn a_project_extension_is_projected_after_the_standalones() {
    let tree = fixture("", &[], &[kit("pk", b"", &["skills/c/SKILL.md"])]);
    let rows = run(&tree).events(0, "a project extension");
    assert_present(&tree, &skill_entries(&["pk-c"]), true);
    assert_eq!(
        sorted(harness_events(&rows)),
        sorted(events_at(
            &tree,
            "skill_created",
            "pk",
            &skill_entries(&["pk-c"])
        ))
    );
}

#[test]
fn under_all_a_standalone_without_a_manifest_is_projected_under_its_name() {
    let tree = fixture(
        "adopt_extensions = 'all'\n",
        &[repo("bare", vec![("skills/d/SKILL.md", SKILL)])],
        &[],
    );
    run(&tree).events(0, "a manifestless standalone");
    assert_present(&tree, &skill_entries(&["bare-d"]), true);
}

#[test]
fn an_opt_out_removes_the_skills_and_agent_copies_its_prefix_owns() {
    let (tree, standalones) = projected(Vec::new());
    let agents = agent_copies(&tree);
    reconfigure(&tree, "", &opted_out(standalones), &[]);

    let rows = run(&tree).events(0, "the opt-out");
    let skills = skill_entries(&["kit-a", "kit-b"]);
    let mut expected = events_at(&tree, "skill_removed", "kit", &skills);
    expected.extend(events_at(&tree, "agent_removed", "kit", &agents));
    assert_eq!(sorted(harness_events(&rows)), sorted(expected));
    assert_present(&tree, &skills, false);
    assert_present(&tree, &agents, false);
}

#[test]
fn an_opt_out_overlapping_a_live_prefix_removes_nothing() {
    for (prefix, skills) in [
        ("kit-x", &["skills/z/SKILL.md"][..]),
        ("kit", &KIT_SKILLS[..]),
    ] {
        let (tree, standalones) = projected(vec![kit("aux", b"prefix = \"aux\"\n", skills)]);
        let agents = agent_copies(&tree);
        let mut standalones = opted_out(standalones);
        standalones[1].entry = match prefix {
            "kit" => "prefix = 'kit'\n",
            _ => "prefix = 'kit-x'\n",
        };
        reconfigure(&tree, "", &standalones, &[]);

        let rows = run(&tree).events(0, prefix);
        assert!(
            harness_events(&rows)
                .iter()
                .all(|(_, repo, _)| repo != "kit"),
            "{prefix}: {rows:?}"
        );
        assert_present(&tree, &skill_entries(&["kit-a", "kit-b"]), true);
        assert_present(&tree, &agents, true);
    }
}

#[test]
fn removing_the_entry_or_changing_its_prefix_withdraws_nothing() {
    for change in ["removed", "kat"] {
        let (tree, mut standalones) = projected(vec![kit("aux", b"prefix = \"aux\"\n", &[])]);
        let agents = agent_copies(&tree);
        if change == "removed" {
            standalones.remove(0);
        } else {
            standalones[0].entry = "prefix = 'kat'\n";
        }
        reconfigure(&tree, "", &standalones, &[]);

        let rows = run(&tree).events(0, change);
        assert!(
            harness_events(&rows)
                .iter()
                .all(|(action, _, _)| !action.ends_with("_removed")),
            "{change}: {rows:?}"
        );
        assert_present(&tree, &skill_entries(&["kit-a", "kit-b"]), true);
        assert_present(&tree, &agents, true);
        if change == "kat" {
            assert_present(&tree, &skill_entries(&["kat-a", "kat-b"]), true);
        }
    }
}

#[test]
fn adoption_off_leaves_every_projected_artifact_and_reports_none() {
    let (tree, standalones) = projected(Vec::new());
    let agents = agent_copies(&tree);
    for standalones in [&standalones[..], &opted_out(vec![kit_repo()])[..]] {
        reconfigure(&tree, "adopt_extensions = 'none'\n", standalones, &[]);
        let rows = run(&tree).events(0, "adoption off");
        assert_eq!(harness_events(&rows), []);
        assert_present(&tree, &skill_entries(&["kit-a", "kit-b"]), true);
        assert_present(&tree, &agents, true);
    }
}

#[test]
fn a_manifest_that_fails_to_load_is_one_projection_error_and_keeps_the_artifacts() {
    let (tree, _) = projected(Vec::new());
    write(&tree, "kit/winter-ext.toml", b"invalid [");

    let ended = run(&tree);
    ended.assert_reported("a manifest that does not load");
    let rows = rows(&ended);
    // The projection reports it while the standalones fan out; the exclude step reports it again after, and the
    // workspace hook step once more after the standalone target.
    let errors: Vec<usize> = (0..rows.len())
        .filter(|&i| rows[i]["type"] == "repo_error" && rows[i]["repo"] == "kit")
        .collect();
    assert_eq!(errors.len(), 3, "{rows:?}");
    let fanned_out = rows
        .iter()
        .position(|e| e["repo"] == "winter-extensions")
        .expect("the refresh of the extension blocks");
    assert!(errors[1] < fanned_out, "{rows:?}");
    let completed = rows
        .iter()
        .position(|e| e["type"] == "target_completed" && e["target"] == "standalone/")
        .expect("the standalone target");
    assert!(completed < errors[2], "{rows:?}");
    assert_eq!(harness_events(&rows), []);
    assert_present(&tree, &skill_entries(&["kit-a", "kit-b"]), true);
}

#[test]
fn a_refused_destination_fails_its_extension_and_the_next_is_still_projected() {
    let tree = fixture(
        "",
        &[
            kit_repo(),
            kit("aux", b"prefix = \"aux\"\n", &["skills/z/SKILL.md"]),
        ],
        &[],
    );
    write(&tree, ".claude/skills/kit-a/held", b"a real directory\n");

    let ended = run(&tree);
    ended.assert_reported("a real directory at a skill destination");
    let rows = rows(&ended);
    assert_eq!(repo_errors(&rows, "kit"), 1, "{rows:?}");
    assert_eq!(standalone_success(&rows), Some(false));
    assert_present(&tree, &skill_entries(&["aux-z"]), true);
    assert!(path(&tree, ".claude/skills/kit-a/held").is_file());
}

#[test]
fn a_standalone_whose_clone_fails_is_not_projected() {
    let tree = fixture("adopt_extensions = 'all'\n", &[kit_repo()], &[]);
    // A non-repository directory at the location fails the checkout but holds a skill the projection would link.
    let gone = Repo {
        name: "gone",
        entry: "",
        files: Vec::new(),
    };
    reconfigure(
        &tree,
        "adopt_extensions = 'all'\n",
        &[kit_repo(), gone],
        &[],
    );
    write(&tree, "gone/winter-ext.toml", b"prefix = \"gone\"\n");
    write(&tree, "gone/skills/g/SKILL.md", SKILL);

    let ended = run(&tree);
    ended.assert_reported("the clone of gone fails");
    let rows = rows(&ended);
    assert_eq!(repo_errors(&rows, "gone"), 1, "{rows:?}");
    assert!(
        harness_events(&rows)
            .iter()
            .all(|(_, repo, _)| repo != "gone"),
        "{rows:?}"
    );
    assert_present(&tree, &skill_entries(&["gone-g"]), false);
    assert_present(&tree, &skill_entries(&["kit-a", "kit-b"]), true);
}

#[test]
fn an_opted_out_manifest_whose_hooks_is_no_table_is_one_warning_and_retracts_nothing() {
    let (tree, standalones) = projected(Vec::new());
    write(
        &tree,
        "kit/winter-ext.toml",
        b"prefix = \"kit\"\nhooks = 1\n",
    );
    reconfigure(&tree, "", &opted_out(standalones), &[]);

    let ended = run(&tree);
    ended.assert_succeeded("an opted-out manifest that does not load");
    assert_eq!(ended.stderr, "kit: hooks must be a table, found integer\n");
    let rows = rows(&ended);
    assert_eq!(harness_events(&rows), []);
    assert_eq!(repo_errors(&rows, "kit"), 0, "{rows:?}");
    assert_present(&tree, &skill_entries(&["kit-a", "kit-b"]), true);
}

#[test]
fn a_live_manifest_whose_hooks_is_no_table_shields_nothing_from_retraction() {
    let (tree, standalones) = projected(vec![kit("aux", b"prefix = \"aux\"\n", &[])]);
    write(
        &tree,
        "aux/winter-ext.toml",
        b"prefix = \"kit\"\nhooks = 1\n",
    );
    reconfigure(&tree, "", &opted_out(standalones), &[]);

    let ended = run(&tree);
    ended.assert_reported("a live manifest that does not load");
    assert_eq!(ended.stderr, "aux: hooks must be a table, found integer\n");
    let rows = rows(&ended);
    // Its projection reports it, and so do the exclude step and the workspace hook step.
    assert_eq!(repo_errors(&rows, "aux"), 3, "{rows:?}");
    let skills = skill_entries(&["kit-a", "kit-b"]);
    assert_eq!(
        sorted(harness_events(&rows)),
        sorted(events_at(&tree, "skill_removed", "kit", &skills))
    );
    assert_present(&tree, &skills, false);
}

#[test]
fn an_unlistable_skill_directory_fails_workspace_projection_and_retraction() {
    let (tree, standalones) = projected(Vec::new());
    reconfigure(&tree, "", &opted_out(standalones), &[]);
    let skills = path(&tree, ".claude/skills");
    fs::set_permissions(&skills, fs::Permissions::from_mode(0o000)).expect("chmod");

    let ended = run(&tree);
    fs::set_permissions(&skills, fs::Permissions::from_mode(0o755)).expect("chmod");
    ended.assert_reported("an unlistable skill directory");
    let rows = rows(&ended);
    assert_eq!(standalone_success(&rows), Some(false));
    assert_eq!(repo_errors(&rows, "workspace"), 1, "{rows:?}");
    assert_eq!(repo_errors(&rows, "kit"), 0, "{rows:?}");
    assert_present(&tree, &skill_entries(&["kit-a", "kit-b"]), true);
}
