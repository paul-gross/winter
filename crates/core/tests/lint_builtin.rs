//! The `extractability` check over isolated directory trees on the host's file system.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use winter_workspace_core::{CORE, CheckStatus, LintFinding, OsFiles, extractability};
use winter_workspace_test_support::TempTree;

fn write(root: &Path, rel: &str, content: &[u8]) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
    fs::write(path, content).expect("a file");
}

fn tree() -> (TempTree, PathBuf) {
    let tree = TempTree::new().expect("an isolated tree");
    let root = tree.root().join("workspace");
    fs::create_dir_all(&root).expect("a root");
    (tree, root)
}

fn run(root: &Path, keys: &[&str], paths: &[PathBuf]) -> Vec<LintFinding> {
    let empty: Vec<String> = Vec::new();
    let adjacency: BTreeMap<&str, &[String]> =
        keys.iter().map(|key| (*key, empty.as_slice())).collect();
    extractability(&OsFiles, root, &adjacency, paths)
}

fn at(findings: &[LintFinding]) -> Vec<(Option<&str>, Option<i64>)> {
    findings
        .iter()
        .map(|finding| (finding.file.as_deref(), finding.line))
        .collect()
}

fn modules(root: &Path) {
    write(
        root,
        "mod-a/winter-ext.toml",
        b"name = \"winter-a\"\nrequires = [\"winter-b\"]\n",
    );
    write(root, "mod-c/winter-ext.toml", b"name = \"winter-c\"\n");
    write(root, "mod-c/a.md", b"");
    write(root, "mod-a/local.md", b"");
    let guide = [
        "winter-b:/x.md",
        "winter-c:/y.md",
        "winter-z:/q.md",
        "```",
        "winter-c:/f.md",
        "```",
        "",
        "<!-- winter-lint:example -->",
        "winter-c:/e.md",
        "",
        "@../mod-c/a.md",
        "@./local.md",
        "winter:/w.md",
    ]
    .join("\n");
    write(root, "mod-a/guide.md", guide.as_bytes());
}

#[test]
fn the_module_tree_gives_three_findings_at_their_lines() {
    let (_tree, root) = tree();
    modules(&root);
    let findings = run(
        &root,
        &["winter-a", "winter-b", "winter-c"],
        std::slice::from_ref(&root),
    );
    // Lines 1, 2, 3 of the guide: `winter-b` is declared, `winter-c` is not, `winter-z` is unknown.
    assert_eq!(
        at(&findings),
        [
            (Some("mod-a/guide.md"), Some(2)),
            (Some("mod-a/guide.md"), Some(3)),
            (Some("mod-a/guide.md"), Some(11)),
        ]
    );
    for finding in &findings {
        assert_eq!(finding.source, CORE);
        assert_eq!(finding.check, "extractability");
        assert_eq!(finding.status, CheckStatus::Fail);
    }
    assert_eq!(
        findings[0].message,
        "`winter-a` references `winter-c` but does not declare it in `requires`"
    );
    assert_eq!(
        findings[1].message,
        "`winter-a` references unknown / uninstalled module `winter-z`"
    );
}

#[test]
fn a_root_document_referencing_an_extension_adds_the_layering_finding() {
    let (_tree, root) = tree();
    modules(&root);
    write(&root, "notes.md", b"winter-c:/z.md\n");
    let findings = run(
        &root,
        &["winter-a", "winter-b", "winter-c"],
        std::slice::from_ref(&root),
    );
    assert_eq!(findings.len(), 4);
    let layering: Vec<_> = findings
        .iter()
        .filter(|finding| finding.file.as_deref() == Some("notes.md"))
        .collect();
    assert_eq!(layering.len(), 1);
    assert_eq!(layering[0].line, Some(1));
    assert_eq!(
        layering[0].message,
        "core module `workspace` references extension `winter-c` (layering violation)"
    );
}

#[test]
fn end_to_end_rules_judge_each_block_on_its_own() {
    let (_tree, root) = tree();
    write(
        &root,
        "modA/winter-ext.toml",
        b"name = \"winter-a\"\nrequires = [\"winter-b\"]\n",
    );
    let doc = [
        "declared winter-b:/x.md",
        "self winter-a:/me.md",
        "core winter:/foo and workspace:/y",
        "undeclared winter-c:/z.md",
        "example winter-d:/q.md <!-- winter-lint:example -->",
        "unknown winter-ghost:/g.md",
    ]
    .join("\n\n");
    write(&root, "modA/doc.md", doc.as_bytes());
    write(&root, "context/guide.md", b"see winter-a:/thing.md");
    let mut findings = run(
        &root,
        &["winter-a", "winter-b", "winter-c", "winter-d"],
        std::slice::from_ref(&root),
    );
    // The directory order is the file system's.
    findings.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
    assert_eq!(
        at(&findings),
        [
            (Some("context/guide.md"), Some(1)),
            (Some("modA/doc.md"), Some(7)),
            (Some("modA/doc.md"), Some(11)),
        ]
    );
    assert!(findings[0].message.contains("layering"));
}

#[test]
fn references_inside_a_fenced_block_are_skipped() {
    let (_tree, root) = tree();
    write(&root, "modA/winter-ext.toml", b"name = \"winter-a\"\n");
    write(
        &root,
        "modA/doc.md",
        b"prose winter-c:/x.md\n```\nexample winter-c:/y.md\n```",
    );
    let findings = run(
        &root,
        &["winter-a", "winter-c"],
        std::slice::from_ref(&root),
    );
    assert_eq!(at(&findings), [(Some("modA/doc.md"), Some(1))]);
}

#[test]
fn pruned_linked_and_non_markdown_files_are_not_read_but_gitignored_ones_are() {
    let (_tree, root) = tree();
    let bad = b"winter-c:/x.md\n";
    write(&root, "node_modules/p.md", bad);
    write(&root, "elsewhere/q.md", bad);
    symlink(root.join("elsewhere"), root.join("linked")).expect("a link");
    write(&root, "notes.txt", bad);
    write(&root, ".gitignore", b"ignored.md\n");
    write(&root, "ignored.md", bad);
    let walked = run(&root, &["winter-c"], std::slice::from_ref(&root));
    let files: Vec<_> = walked.iter().filter_map(|f| f.file.as_deref()).collect();
    assert!(files.contains(&"ignored.md"));
    assert!(files.contains(&"elsewhere/q.md"));
    assert!(!files.contains(&"node_modules/p.md"));
    assert!(!files.contains(&"notes.txt"));
    assert!(!files.iter().any(|file| file.starts_with("linked")));
}

#[test]
fn a_path_given_as_a_file_and_inside_a_walked_directory_is_checked_once() {
    let (_tree, root) = tree();
    write(&root, "a.md", b"winter-c:/x.md\n");
    let findings = run(
        &root,
        &["winter-c"],
        &[root.join("a.md"), root.clone(), root.join("a.md")],
    );
    assert_eq!(at(&findings), [(Some("a.md"), Some(1))]);
}

#[test]
fn a_non_utf8_manifest_is_one_file_less_fail_after_the_first_files_findings() {
    let (_tree, root) = tree();
    write(&root, "m/winter-ext.toml", &[0xff, 0xfe, 0x00]);
    write(&root, "m/a.md", b"winter-c:/x.md\n");
    write(&root, "m/b.md", b"winter-c:/x.md\n");
    let findings = run(
        &root,
        &["winter-c"],
        &[root.join("m/a.md"), root.join("m/b.md")],
    );
    assert_eq!(
        at(&findings),
        [
            (Some("m/a.md"), Some(1)),
            (None, None),
            (Some("m/b.md"), Some(1)),
        ]
    );
    assert_eq!(
        findings[0].message,
        "`m` references `winter-c` but does not declare it in `requires`"
    );
    assert_eq!(findings[1].check, "extractability");
    assert_eq!(findings[1].status, CheckStatus::Fail);
    assert_eq!(findings[1].message, "`m/winter-ext.toml` is not UTF-8");
}
