//! Read-only agent copy inspection in isolated fixture workspaces.
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use winter_workspace_core::{
    AgentDrift, AgentIssue, DriftError, OsFiles, ReadFiles, SourceError, agent_drift, known_agents,
    load_workspace, resolve_extensions,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

const CONFIG: &str = "adopt_extensions = \"all\"\n[[standalone_repository]]\nname = \"kit\"\n[model_tiers.custom]\nclaude = \"model\"\ncodex = \"model\"\nopencode = \"model\"\n";
const SOURCE: &str = "---\nname: a\ndescription: agent\nmodel: custom\n---\n";
const PATHS: [&str; 3] = [
    ".claude/agents/kit-a.md",
    ".codex/agents/kit-a.toml",
    ".opencode/agent/kit-a.md",
];
fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}
fn fixture() -> TempTree {
    let tree = TempTree::new().unwrap();
    let root = WorkspaceBuilder::new(&tree)
        .config(CONFIG)
        .file("kit/winter-ext.toml", b"prefix = \"kit\"\n")
        .file("kit/agents/a.md", SOURCE.as_bytes())
        .build()
        .unwrap()
        .root;
    for (path, bytes) in PATHS.into_iter().zip([
        "---\nname: a\ndescription: agent\nmodel: model\n---\n",
        "name = \"a\"\ndescription = \"agent\"\nmodel = \"model\"\n",
        "---\ndescription: agent\nmodel: model\nmode: subagent\n---\n",
    ]) {
        write(&root.join(path), bytes.as_bytes());
    }
    tree
}
fn inspect(files: &dyn ReadFiles, root: &Path) -> (Vec<AgentDrift>, Vec<DriftError>) {
    let workspace = load_workspace(files, root).unwrap();
    let set = resolve_extensions(files, &workspace);
    let mut errors = Vec::new();
    let known = known_agents(
        files,
        &set.extensions.iter().collect::<Vec<_>>(),
        workspace.config.adopt_extensions,
        &mut |extension, path, cause| {
            if matches!(cause, SourceError::NotUtf8) {
                errors.push(DriftError::AgentNotUtf8 {
                    extension: extension.into(),
                    path: path.into(),
                });
            }
        },
        &mut |_| {},
    );
    (agent_drift(files, &workspace, &set, &known), errors)
}
fn drift(tree: &TempTree) -> Vec<AgentDrift> {
    inspect(&OsFiles, &tree.workspace_dir()).0
}

#[test]
fn copies_are_in_sync_and_inspection_changes_neither_bytes_nor_mtimes() {
    let tree = fixture();
    let root = tree.workspace_dir();
    let paths: Vec<_> = PATHS
        .iter()
        .map(|p| root.join(p))
        .chain([
            root.join("kit/agents/a.md"),
            root.join("kit/winter-ext.toml"),
            root.join(".winter/config.toml"),
        ])
        .collect();
    let before: Vec<_> = paths
        .iter()
        .map(|p| {
            (
                fs::read(p).unwrap(),
                fs::metadata(p).unwrap().modified().unwrap(),
            )
        })
        .collect();
    let snapshot_before = snapshot(tree.root());
    let result = drift(&tree);
    assert_eq!(result.len(), 3);
    for d in result {
        assert_eq!(d.expected, 1);
        assert!(d.issues.is_empty(), "{d:?}");
        assert!(d.failures.is_empty());
    }
    assert_eq!(snapshot_before, snapshot(tree.root()));
    assert_eq!(
        before,
        paths
            .iter()
            .map(|p| (
                fs::read(p).unwrap(),
                fs::metadata(p).unwrap().modified().unwrap()
            ))
            .collect::<Vec<_>>()
    );
}
#[test]
fn changed_tier_and_edited_removed_orphaned_copies_are_reported() {
    let tree = fixture();
    let root = tree.workspace_dir();
    write(
        &root.join(".winter/config.toml"),
        CONFIG.replace("\"model\"", "\"different\"").as_bytes(),
    );
    for d in drift(&tree) {
        assert_eq!(d.issues.len(), 1);
        assert!(matches!(d.issues[0], AgentIssue::Stale(_)));
    }
    write(&root.join(".winter/config.toml"), CONFIG.as_bytes());
    write(&root.join(PATHS[0]), b"edited");
    fs::remove_file(root.join(PATHS[1])).unwrap();
    write(&root.join(".opencode/agent/kit-old.md"), b"old");
    write(&root.join(".opencode/agent/foreign-old.md"), b"old");
    let d = drift(&tree);
    assert_eq!(d[0].issues, [AgentIssue::Stale("kit-a.md".into())]);
    assert_eq!(d[1].issues, [AgentIssue::Missing("kit-a.toml".into())]);
    assert_eq!(d[2].issues, [AgentIssue::Orphaned("kit-old.md".into())]);
}
#[test]
fn broken_and_non_utf8_sources_leave_orphans() {
    let tree = fixture();
    let root = tree.workspace_dir();
    let source = root.join("kit/agents/a.md");
    write(&source, b"broken");
    for d in drift(&tree) {
        assert_eq!(d.expected, 0);
        assert!(matches!(d.issues[0], AgentIssue::Orphaned(_)));
    }
    write(&source, &[0xff]);
    let (all, errors) = inspect(&OsFiles, &root);
    assert_eq!(
        errors,
        [DriftError::AgentNotUtf8 {
            extension: "kit".into(),
            path: source
        }]
    );
    for d in all {
        assert!(matches!(d.issues[0], AgentIssue::Orphaned(_)));
    }
}
#[test]
fn unmapped_codex_is_a_failure_and_claude_is_compared() {
    let tree = fixture();
    let root = tree.workspace_dir();
    write(
        &root.join(".winter/config.toml"),
        CONFIG.replace("codex = \"model\"\n", "").as_bytes(),
    );
    write(&root.join(PATHS[0]), b"edited");
    let d = drift(&tree);
    assert_eq!(d[0].issues, [AgentIssue::Stale("kit-a.md".into())]);
    assert_eq!(d[1].failures.len(), 1);
    assert_eq!(d[1].failures[0].0, "kit-a.toml");
    assert!(d[1].failures[0].1.to_string().contains("custom"));
    assert!(d[1].issues.is_empty());
}
#[test]
fn no_loaded_manifest_collects_no_copies_and_none_returns_nothing() {
    let tree = fixture();
    let root = tree.workspace_dir();
    write(&root.join("kit/winter-ext.toml"), b"prefix = 3\n");
    for d in drift(&tree) {
        assert_eq!(d.expected, 0);
        assert!(d.issues.is_empty());
    }
    write(
        &root.join(".winter/config.toml"),
        CONFIG.replace("\"all\"", "\"none\"").as_bytes(),
    );
    assert!(drift(&tree).is_empty());
}
struct Unreadable(PathBuf);
impl ReadFiles for Unreadable {
    fn read(&self, p: &Path) -> io::Result<Option<Vec<u8>>> {
        if p == self.0 {
            Err(io::ErrorKind::PermissionDenied.into())
        } else {
            OsFiles.read(p)
        }
    }
    fn is_file(&self, p: &Path) -> bool {
        OsFiles.is_file(p)
    }
    fn exists(&self, p: &Path) -> bool {
        OsFiles.exists(p)
    }
    fn missing(&self, p: &Path) -> bool {
        OsFiles.missing(p)
    }
    fn is_dir(&self, p: &Path) -> bool {
        OsFiles.is_dir(p)
    }
    fn is_executable(&self, p: &Path) -> bool {
        OsFiles.is_executable(p)
    }
    fn entries(&self, p: &Path) -> io::Result<Vec<OsString>> {
        OsFiles.entries(p)
    }
    fn read_link(&self, p: &Path) -> io::Result<Option<PathBuf>> {
        OsFiles.read_link(p)
    }
}
#[test]
fn unreadable_existing_copy_is_distinct_from_missing() {
    let tree = fixture();
    let root = tree.workspace_dir();
    let d = inspect(&Unreadable(root.join(PATHS[0])), &root).0;
    assert_eq!(d[0].issues, [AgentIssue::Unreadable("kit-a.md".into())]);
}

#[test]
fn invalid_native_fields_are_sorted_failures_not_orphans() {
    let tree = fixture();
    let root = tree.workspace_dir();
    for name in ["z", "b"] {
        write(
            &root.join(format!("kit/agents/{name}.md")),
            format!(
                "---\nname: {name}\ndescription: agent\nmodel: custom\ncodex:\n  bad: null\n---\n"
            )
            .as_bytes(),
        );
        write(&root.join(format!(".codex/agents/kit-{name}.toml")), b"old");
    }
    let d = drift(&tree);
    assert_eq!(
        d[1].failures
            .iter()
            .map(|f| f.0.as_str())
            .collect::<Vec<_>>(),
        ["kit-b.toml", "kit-z.toml"]
    );
    assert!(
        d[1].failures
            .iter()
            .all(|f| f.1.to_string().contains("bad"))
    );
    assert!(d[1].issues.is_empty());
}
