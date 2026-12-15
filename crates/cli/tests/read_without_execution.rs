//! Commands that only read, and the help of every command, start no hook, probe, or lint script.
//!
//! The fixture workspace declares every kind of script a contribution can name, in a standalone extension, a
//! project extension, and the workspace configuration. Each script appends its own name to one marker file.
//! No run of a reading command may leave that file behind.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use winter_workspace_test_support::{Exit, TempTree, WorkspaceBuilder, invoke};

const BINARY: &str = env!("CARGO_BIN_EXE_winter-workspace");

/// The marker file, relative to the root of the tree; every script appends its name to it.
const MARKER: &str = "markers.log";

/// The scripts of the fixture, each the path it is written at below the workspace directory.
const SCRIPTS: [&str; 12] = [
    ".winter/ext/tools/hooks/env-init.sh",
    ".winter/ext/tools/hooks/env-destroy.sh",
    ".winter/ext/tools/hooks/reconcile.sh",
    ".winter/ext/tools/doctor.sh",
    ".winter/ext/tools/lint-a.sh",
    ".winter/ext/tools/lint-b.sh",
    "projects/api/hooks/env-init.sh",
    "projects/api/doctor.sh",
    "projects/api/lint-a.sh",
    "projects/api/lint-b.sh",
    "scripts/workspace-doctor.sh",
    "scripts/workspace-lint.sh",
];

const MANIFEST: &str = r#"[hooks]
on_env_init = "hooks/env-init.sh"
on_env_destroy = "hooks/env-destroy.sh"
on_workspace_reconcile = "hooks/reconcile.sh"
doctor = "doctor.sh"
lint = ["lint-a.sh", "lint-b.sh"]
"#;

const PROJECT_MANIFEST: &str = r#"[hooks]
on_env_init = "hooks/env-init.sh"
on_env_destroy = "hooks/env-init.sh"
on_workspace_reconcile = "hooks/env-init.sh"
doctor = "doctor.sh"
lint = ["lint-a.sh", "lint-b.sh"]
"#;

const CONFIG: &str = r#"
doctor = "scripts/workspace-doctor.sh"
lint = ["scripts/workspace-lint.sh"]

[[project_repository]]
name = "api"
url = "https://fixture.invalid/api.git"

[[standalone_repository]]
name = "tools"
path = ".winter/ext/tools"
"#;

fn marker(tree: &TempTree) -> PathBuf {
    tree.root().join(MARKER)
}

/// The workspace of the fixture: every script is written, executable, and appends its path to the marker.
fn fixture() -> TempTree {
    let tree = TempTree::new().expect("an isolated tree");
    let seed = winter_workspace_test_support::CommitSpec {
        message: "seed".into(),
        files: vec![("README".into(), b"fixture\n".to_vec())],
        ..Default::default()
    };
    WorkspaceBuilder::new(&tree)
        .config(CONFIG)
        .state("[env_index]\nfeat = 20\n")
        .remote("api", vec![seed])
        .project("api")
        .env_worktree("feat", "api")
        .root_repository("")
        .build()
        .expect("a workspace");
    let root = tree.workspace_dir();
    for (manifest, directory) in [
        (MANIFEST, ".winter/ext/tools"),
        (PROJECT_MANIFEST, "projects/api"),
    ] {
        let path = root.join(directory).join("winter-ext.toml");
        fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
        fs::write(path, manifest).expect("a manifest");
    }
    for script in SCRIPTS {
        let text = format!(
            "#!/bin/sh\nprintf '%s\\n' '{script}' >> '{}'\n",
            marker(&tree).display()
        );
        tree.executable(&root.join(script), &text)
            .expect("a script");
    }
    tree
}

/// The command paths the command files name: each file one path, each group directory one path.
fn command_paths() -> BTreeSet<Vec<String>> {
    let commands = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/src/commands");
    let mut paths = BTreeSet::new();
    let name = |entry: &fs::DirEntry| {
        let file = entry.file_name().to_string_lossy().into_owned();
        file.strip_suffix(".rs").unwrap_or(&file).replace('_', "-")
    };
    for entry in fs::read_dir(&commands).expect("the commands directory") {
        let entry = entry.expect("an entry");
        if entry.path().is_dir() {
            let group = name(&entry);
            for inner in fs::read_dir(entry.path()).expect("a group directory") {
                paths.insert(vec![group.clone(), name(&inner.expect("an entry"))]);
            }
            paths.insert(vec![group]);
        } else {
            paths.insert(vec![name(&entry)]);
        }
    }
    paths
}

/// Runs the binary with `args` and returns what it wrote and how it ended; the exit is not judged here.
fn run_observed(tree: &TempTree, args: &[&str]) -> winter_workspace_test_support::Observation {
    let mut invocation = tree.invocation(Path::new(BINARY));
    invocation.args = args.iter().map(Into::into).collect();
    let observed = invoke(invocation).expect("an observation");
    assert!(
        matches!(observed.exit, Exit::Code(_)),
        "winter {} ended by a signal: {observed:?}",
        args.join(" ")
    );
    observed
}

/// Runs the binary with `args` and returns its stdout; only what runs is in question, not how it ended.
fn run(tree: &TempTree, args: &[&str]) -> String {
    String::from_utf8_lossy(&run_observed(tree, args).stdout).into_owned()
}

/// The first column of a command section, including the root's task categories.
fn listed(help: &str) -> Vec<String> {
    help.lines()
        .take_while(|line| !matches!(*line, "Arguments:" | "Options:"))
        .filter_map(|line| line.strip_prefix("  "))
        .filter(|line| line.starts_with(|c: char| c.is_ascii_lowercase()))
        .filter_map(|line| line.split_ascii_whitespace().next())
        .map(str::to_owned)
        .collect()
}

/// Asserts the marker is absent after `command`, naming the command and the scripts that ran.
fn assert_nothing_ran(tree: &TempTree, command: &[&str]) {
    let marker = marker(tree);
    if marker.exists() {
        let ran = fs::read_to_string(&marker).unwrap_or_default();
        panic!(
            "`winter {}` ran a contribution script; the marker lists:\n{ran}",
            command.join(" ")
        );
    }
}

#[test]
fn the_control_script_writes_the_marker() {
    let tree = fixture();
    let script = tree.workspace_dir().join(SCRIPTS[0]);
    let status = Command::new(&script).status().expect("the script starts");
    assert!(status.success());
    assert_eq!(
        fs::read_to_string(marker(&tree)).expect("the marker"),
        format!("{}\n", SCRIPTS[0])
    );
    fs::remove_file(marker(&tree)).expect("the marker is removed");
    assert_nothing_ran(&tree, &["(control)"]);
}

#[test]
fn reading_commands_run_no_contribution() {
    let tree = fixture();
    let reading: [&[&str]; 15] = [
        &["status"],
        &["status", "--json"],
        &["env", "list"],
        &["env", "show", "feat"],
        &["inspect", "worktrees"],
        &["env", "index", "feat"],
        &["diff"],
        &["inspect", "fingerprint"],
        &["prune"],
        &["repo", "list"],
        &["inspect", "dependencies"],
        &["inspect", "dependencies", "--json"],
        &["context"],
        &["context", "topics"],
        &["--help"],
    ];
    for command in reading {
        let observed = run_observed(&tree, command);
        let stdout = String::from_utf8_lossy(&observed.stdout);
        let stderr = String::from_utf8_lossy(&observed.stderr);
        // `status` exits 1 only to report the standalone that is a plain directory, after it has read and
        // printed the whole workspace; every other command in the list succeeds.
        let status = command.starts_with(&["status"]);
        let expected = if status { 1 } else { 0 };
        assert_eq!(
            observed.exit,
            Exit::Code(expected),
            "{command:?}: {observed:?}"
        );
        if status {
            assert_eq!(
                stderr.trim_end(),
                "warning: standalone/tools — not a git repository"
            );
            assert!(
                stdout.contains("feat"),
                "{command:?} printed no env: {stdout}"
            );
            assert!(
                stdout.contains("tools") || stdout.contains("api"),
                "{stdout}"
            );
        }
        assert_nothing_ran(&tree, command);
    }
}

#[test]
fn help_of_every_command_runs_no_contribution() {
    let tree = fixture();
    let paths = command_paths();
    assert!(paths.len() > 10, "{paths:?}");
    for path in &paths {
        let mut args: Vec<&str> = path.iter().map(String::as_str).collect();
        args.push("--help");
        run(&tree, &args);
        assert_nothing_ran(&tree, &args);
    }
}

#[test]
fn the_help_loop_visits_every_command_the_help_lists() {
    let tree = fixture();
    let paths = command_paths();
    let commands = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/src/commands");
    let files = fs::read_dir(&commands)
        .expect("the commands directory")
        .flatten()
        .map(|entry| match entry.path().is_dir() {
            true => {
                // A runnable group such as `provision` already has a file of its own.
                let group_only = !entry.path().with_extension("rs").is_file();
                usize::from(group_only) + fs::read_dir(entry.path()).expect("a group").count()
            }
            false => 1,
        })
        .sum::<usize>();
    assert_eq!(paths.len(), files, "one path per distinct command or group");

    let mut listings = vec![(Vec::new(), run(&tree, &["--help"]))];
    for path in paths.iter().filter(|path| path.len() == 1) {
        let help = run(&tree, &[path[0].as_str(), "--help"]);
        listings.push((path.clone(), help));
    }
    for (parent, help) in listings {
        let names = listed(&help);
        if parent.is_empty() {
            assert!(names.iter().any(|name| name == "status"), "{help}");
        }
        for name in names {
            let mut path = parent.clone();
            path.push(name);
            assert!(paths.contains(&path), "{path:?} is listed but not visited");
        }
    }
}
