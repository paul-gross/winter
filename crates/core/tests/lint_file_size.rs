//! The `file-size` check over isolated directory trees on the host's file system, with the host's git.

#[path = "support/programs.rs"]
mod programs;

use std::fs;
use std::path::{Path, PathBuf};

use winter_workspace_core::{
    CORE, CheckStatus, Diagnostics, FileSizeLimits, Level, LintFinding, Log, OsFiles, file_size,
};
use winter_workspace_test_support::{Git, TempTree};

fn write(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
    fs::write(path, content).expect("a file");
}

fn tree() -> (TempTree, PathBuf) {
    let tree = TempTree::new().expect("an isolated tree");
    let root = tree.workspace_dir();
    fs::create_dir_all(&root).expect("a root");
    (tree, root)
}

/// The findings and the stderr of one run at `log`.
fn run(
    tree: &TempTree,
    root: &Path,
    limits: (i64, i64),
    paths: &[PathBuf],
    log: Log,
) -> (Vec<LintFinding>, String) {
    let programs = programs::pinned(tree);
    let mut err = Vec::new();
    let mut diagnostics = Diagnostics { err: &mut err, log };
    let limits = FileSizeLimits {
        injected_bytes: limits.0,
        reference_bytes: limits.1,
    };
    let findings = file_size(&OsFiles, &programs, &mut diagnostics, root, &limits, paths);
    (findings, String::from_utf8(err).expect("UTF-8"))
}

const DEBUG: Log = Log {
    threshold: Level::Debug,
    switched: false,
};

fn files_of(findings: &[LintFinding]) -> Vec<&str> {
    findings
        .iter()
        .map(|finding| finding.file.as_deref().expect("a file"))
        .collect()
}

fn git_repo(tree: &TempTree, dir: &Path) {
    Git::new(tree)
        .expect("git")
        .init(dir, "main")
        .expect("a repository");
}

#[test]
fn the_injected_and_the_reference_thresholds_apply_by_import() {
    let (tree, root) = tree();
    let api = root.join("projects/api");
    git_repo(&tree, &api);
    write(&root, "AGENTS.md", "@projects/api/eager.md\n");
    write(&api, "eager.md", "aaaaaaaaaaaaaaa\n");
    write(&api, "plain.md", "aaaaaaaaaaaaaaa\n");
    write(&api, "long.md", "aaaaaaaaaaaaaaaaaaaaaaaaa\n");

    let (mut findings, _) = run(
        &tree,
        &root,
        (10, 20),
        std::slice::from_ref(&api),
        Log::DEFAULT,
    );
    findings.sort_by(|a, b| a.file.cmp(&b.file));

    assert_eq!(
        files_of(&findings),
        ["projects/api/eager.md", "projects/api/long.md"]
    );
    assert_eq!(
        findings[0].message,
        "projects/api/eager.md: 16 effective bytes (16 raw) exceeds the injected threshold of 10 \
         effective bytes"
    );
    assert!(
        findings[0]
            .remediation
            .as_deref()
            .expect("a remediation")
            .ends_with("under [core_checks.file_size] injected_bytes.")
    );
    assert_eq!(
        findings[1].message,
        "projects/api/long.md: 26 effective bytes (26 raw) exceeds the reference threshold of 20 \
         effective bytes"
    );
    assert!(
        findings[1]
            .remediation
            .as_deref()
            .expect("a remediation")
            .ends_with("under [core_checks.file_size] reference_bytes.")
    );
    for finding in &findings {
        assert_eq!(finding.source, CORE);
        assert_eq!(finding.check, "file-size");
        assert_eq!(finding.status, CheckStatus::Fail);
        assert_eq!(finding.line, None);
    }
}

#[test]
fn a_negative_threshold_fails_every_file_even_an_empty_one() {
    let (tree, root) = tree();
    write(&root, "a.md", "");
    write(&root, "docs/b.md", "b\n");

    let (findings, _) = run(
        &tree,
        &root,
        (-1, -1),
        std::slice::from_ref(&root),
        Log::DEFAULT,
    );

    let mut files = files_of(&findings);
    files.sort_unstable();
    assert_eq!(files, ["a.md", "docs/b.md"]);
}

#[test]
fn ignored_files_are_not_measured_when_walked_and_are_when_named() {
    let (tree, root) = tree();
    git_repo(&tree, &root);
    write(&root, ".gitignore", "ignored.md\né.md\n");
    write(&root, "ignored.md", "x\n");
    write(&root, "é.md", "x\n");
    write(&root, "node_modules/dep.md", "x\n");
    write(&root, "kept.md", "x\n");

    let (walked, stderr) = run(&tree, &root, (-1, -1), std::slice::from_ref(&root), DEBUG);
    assert_eq!(files_of(&walked), ["kept.md"]);
    assert!(
        stderr.contains("dropped 2 of 3 candidate(s) as gitignored"),
        "{stderr}"
    );

    let (named, _) = run(&tree, &root, (-1, -1), &[root.join("ignored.md")], DEBUG);
    assert_eq!(files_of(&named), ["ignored.md"]);
}

#[test]
fn a_subdirectory_of_a_repository_is_not_filtered() {
    let (tree, root) = tree();
    git_repo(&tree, &root);
    write(&root, ".gitignore", "ignored.md\n");
    write(&root, "sub/ignored.md", "x\n");
    let sub = root.join("sub");

    let (findings, stderr) = run(&tree, &root, (-1, -1), std::slice::from_ref(&sub), DEBUG);

    assert_eq!(files_of(&findings), ["sub/ignored.md"]);
    assert!(
        stderr.contains(&format!(
            "{} is not its own git toplevel; leaving 1 candidate(s) unfiltered",
            sub.display()
        )),
        "{stderr}"
    );
}

#[test]
fn a_failed_check_ignore_leaves_its_batch_unfiltered_with_a_warning() {
    let (tree, root) = tree();
    let top = root.join("proj");
    write(&top, "a.md", "x\n");
    write(&top, "b.md", "x\n");
    let resolved = fs::canonicalize(&top).expect("a path");
    tree.executable(
        &tree.root().join("bin/git"),
        &format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  case \"$a\" in\n    rev-parse) echo '{}'; exit 0;;\n    \
             check-ignore) echo boom >&2; exit 128;;\n  esac\ndone\nexit 1\n",
            resolved.display()
        ),
    )
    .expect("a stand-in git");

    let (findings, stderr) = run(
        &tree,
        &root,
        (-1, -1),
        std::slice::from_ref(&top),
        Log::DEFAULT,
    );

    let mut files = files_of(&findings);
    files.sort_unstable();
    assert_eq!(files, ["proj/a.md", "proj/b.md"]);
    assert!(
        stderr.contains(&format!(
            "git check-ignore failed in {} (exit 128): 2 candidate(s) left unfiltered: boom",
            top.display()
        )),
        "{stderr}"
    );
}

#[test]
fn an_ignored_file_found_by_the_walk_is_still_measured_when_named_after_it() {
    let (tree, root) = tree();
    git_repo(&tree, &root);
    write(&root, ".gitignore", "ignored.md\n");
    write(&root, "ignored.md", "x\n");

    let paths = [root.clone(), root.join("ignored.md")];
    let (findings, _) = run(&tree, &root, (-1, -1), &paths, Log::DEFAULT);

    assert_eq!(files_of(&findings), ["ignored.md"]);
}
