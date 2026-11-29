//! A stand-in git before the host's on the pinned `PATH` of a tree, and the calls it notes.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use winter_workspace_test_support::TempTree;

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
