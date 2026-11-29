//! A stand-in git before the host's on the pinned `PATH` of a tree, the calls it notes, and the repository
//! around a workspace that a git searching upward would act on.
//!
//! A component test file declares it with `#[path = "support/stand_in_git.rs"] mod stand_in_git;`.

#![allow(dead_code, reason = "each test target uses part of the module")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use winter_workspace_test_support::{CommitSpec, Git, TempTree};

/// Puts `script` before the host's git on the pinned `PATH` of `tree`; `$PATH` in it no longer holds the
/// stand-in.
pub fn install(tree: &TempTree, script: &str) {
    let stub = tree.root().join("bin/git");
    let text = format!("#!/bin/sh\nPATH=${{PATH#*:}}\nexport PATH\n{script}\n");
    fs::write(&stub, text).expect("a stand-in git");
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("an executable");
}

/// Installs a stand-in that notes the working directory and the arguments of each call, runs `first`, and then
/// runs the host's git.
pub fn record(tree: &TempTree, first: &str) {
    let calls = calls_file(tree);
    install(
        tree,
        &format!(
            "printf '%s|%s\\n' \"$(pwd)\" \"$*\" >>'{}'\n{first}\nexec git \"$@\"",
            calls.display()
        ),
    );
}

/// The calls noted so far, each as the directory below `root` and the arguments.
pub fn calls(tree: &TempTree, root: &Path) -> Vec<(String, String)> {
    let root = fs::canonicalize(root).expect("the root");
    fs::read_to_string(calls_file(tree))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let (cwd, args) = line.split_once('|').expect("a call");
            let cwd = PathBuf::from(cwd);
            let below = cwd.strip_prefix(&root).unwrap_or(&cwd);
            (below.display().to_string(), args.to_owned())
        })
        .collect()
}

fn calls_file(tree: &TempTree) -> PathBuf {
    tree.root().join("git-calls")
}

/// Makes the workspace `root` a repository on `main` that follows the remote `root` of the tree and is level
/// with it: what a git that searched upward from a broken checkout would act on.
pub fn enclose(tree: &TempTree, root: &Path) {
    let git = Git::new(tree).expect("git");
    let scratch = tree.root().join("enclosing");
    git.init(&scratch, "main").expect("a repository");
    fs::rename(scratch.join(".git"), root.join(".git")).expect("a rename");
    let first = CommitSpec {
        message: "root".to_owned(),
        files: vec![("root.txt".to_owned(), b"root\n".to_vec())],
        ..CommitSpec::default()
    };
    git.commit(root, &first).expect("a commit");
    let remote = git
        .bare_remote("root", "main", &[])
        .expect("a remote")
        .display()
        .to_string();
    git.run(root, &["remote", "add", "origin", &remote])
        .expect("a remote of the root");
    git.run(
        root,
        &["push", "--quiet", "--set-upstream", "origin", "main"],
    )
    .expect("a push");
}
