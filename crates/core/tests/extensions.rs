//! Extension membership over isolated workspace fixtures.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use winter_workspace_core::{
    AdoptExtensions, Contribution, ExtensionKind, LoadMode, ManifestError, Membership, OsFiles,
    ReadFiles, SourceDirKey, adopts, load_extension_manifest, load_workspace, refresh_manifest,
    resolve_extensions,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

const CONFIG: &str = r#"
[[standalone_repository]]
name = "stand"
path = "custom"
prefix = "foo"
config_dir = "linked"
[[standalone_repository]]
name = "off"
extension = false
[[standalone_repository]]
name = "double"
[[project_repository]]
name = "double"
load = "lazy"
entry = ["project"]
[[project_repository]]
name = "project"
[[project_repository]]
name = "lazy"
load = "lazy"
[[project_repository]]
name = "entry"
entry = ["context"]
[[project_repository]]
name = "none"
load = "none"
[[project_repository]]
name = "plain"
[[project_repository]]
name = "nested"
nested = true
"#;

fn names(items: &[winter_workspace_core::Extension]) -> Vec<&str> {
    items.iter().map(|e| e.name.as_str()).collect()
}

#[test]
fn manifest_rejects_real_symlink_escape_without_changing_the_tree() {
    let tree = TempTree::new().expect("tree");
    let root = WorkspaceBuilder::new(&tree)
        .config("[[project_repository]]\nname = \"kit\"\n")
        .file(
            "projects/kit/winter-ext.toml",
            b"skills_dir = \"linked/skills\"\n",
        )
        .file("outside/skills/keep", b"outside checkout\n")
        .file("projects/kit/keep", b"inside checkout\n")
        .build()
        .expect("workspace")
        .root;
    std::os::unix::fs::symlink("../../outside", root.join("projects/kit/linked"))
        .expect("escape link");
    let workspace = load_workspace(&OsFiles, &root).expect("configuration");
    let set = resolve_extensions(&OsFiles, &workspace);
    assert_eq!(names(&set.extensions), ["kit"]);
    let extension = &set.extensions[0];
    assert!(extension.manifest);
    let before = snapshot(tree.root());

    let result = load_extension_manifest(&OsFiles, extension, extension.manifest);

    assert_eq!(
        result.expect_err("skills directory escapes the checkout through a real link"),
        ManifestError::SourceDirEscape {
            key: SourceDirKey::SkillsDir,
            value: "linked/skills".to_owned(),
        }
    );
    assert_eq!(snapshot(tree.root()), before);
}

#[test]
fn membership_provenance_and_refresh_are_independent_of_adoption_mode() {
    for mode in ["none", "winter", "all"] {
        let tree = TempTree::new().expect("tree");
        let root = WorkspaceBuilder::new(&tree)
            .config(&format!("adopt_extensions = \"{mode}\"\n{CONFIG}"))
            .file("projects/project/winter-ext.toml", b"")
            .file("off/winter-ext.toml", b"")
            .file("bz/project/winter-ext.toml", b"")
            .build()
            .expect("workspace")
            .root;
        std::fs::create_dir(root.join("actual")).expect("directory");
        std::os::unix::fs::symlink("actual", root.join("linked")).expect("link");
        let workspace = load_workspace(&OsFiles, &root).expect("configuration");
        let set = resolve_extensions(&OsFiles, &workspace);
        assert_eq!(names(&set.extensions), ["stand", "double", "project"]);
        assert_eq!(names(&set.context_only), ["lazy", "entry"]);
        assert_eq!(names(&set.opted_out), ["off", "nested"]);
        let stand = &set.extensions[0];
        assert_eq!(stand.kind, ExtensionKind::Standalone);
        assert_eq!(stand.membership, Membership::Adopted);
        assert_eq!(stand.source, root.join("custom"));
        assert_eq!(stand.config_dir, root.join("actual"));
        assert_eq!(stand.prefix.as_deref(), Some("foo"));
        assert!(!stand.manifest);
        assert!(set.opted_out[0].manifest);
        assert_eq!(set.extensions[1].load, Some(LoadMode::Lazy));
        assert_eq!(
            set.extensions[1].entry.as_deref(),
            Some(["project".to_owned()].as_slice())
        );
        assert_eq!(set.extensions[2].kind, ExtensionKind::Project);
        assert_eq!(set.extensions[2].source, root.join("projects/project"));
        assert_eq!(set.extensions[2].prefix, None);
        std::fs::create_dir_all(root.join("projects/lazy")).expect("checkout");
        std::fs::write(root.join("projects/lazy/winter-ext.toml"), b"").expect("manifest");
        assert_eq!(
            names(&resolve_extensions(&OsFiles, &workspace).extensions),
            ["stand", "double", "project", "lazy"]
        );
        let mut lazy = set.context_only[0].clone();
        refresh_manifest(&OsFiles, &mut lazy);
        assert!(lazy.manifest);
        std::fs::remove_file(root.join("projects/lazy/winter-ext.toml")).expect("remove");
        refresh_manifest(&OsFiles, &mut lazy);
        assert!(!lazy.manifest);
    }
}

struct Counting {
    files: AtomicUsize,
    reads: AtomicUsize,
    paths: Mutex<Vec<PathBuf>>,
}
impl ReadFiles for Counting {
    fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        OsFiles.read(path)
    }
    fn is_file(&self, path: &Path) -> bool {
        self.files.fetch_add(1, Ordering::SeqCst);
        self.paths.lock().expect("paths").push(path.to_owned());
        OsFiles.is_file(path)
    }
    fn exists(&self, path: &Path) -> bool {
        OsFiles.exists(path)
    }
    fn missing(&self, path: &Path) -> bool {
        OsFiles.missing(path)
    }
    fn is_dir(&self, path: &Path) -> bool {
        OsFiles.is_dir(path)
    }
    fn is_executable(&self, path: &Path) -> bool {
        OsFiles.is_executable(path)
    }
    fn entries(&self, path: &Path) -> io::Result<Vec<OsString>> {
        OsFiles.entries(path)
    }
    fn read_link(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        OsFiles.read_link(path)
    }
}

#[test]
fn one_probe_per_distinct_name_and_no_mutation() {
    let tree = TempTree::new().expect("tree");
    let root = WorkspaceBuilder::new(&tree)
        .config(
            r#"
[[standalone_repository]]
name = "a"
[[standalone_repository]]
name = "b"
[[project_repository]]
name = "a"
[[project_repository]]
name = "c"
[[project_repository]]
name = "d"
[[project_repository]]
name = "e"
[[project_repository]]
name = "f"
"#,
        )
        .build()
        .expect("workspace")
        .root;
    let workspace = load_workspace(&OsFiles, &root).expect("configuration");
    let before = snapshot(&root);
    let files = Counting {
        files: AtomicUsize::new(0),
        reads: AtomicUsize::new(0),
        paths: Mutex::new(Vec::new()),
    };
    resolve_extensions(&files, &workspace);
    assert_eq!(files.files.load(Ordering::SeqCst), 6);
    assert_eq!(files.reads.load(Ordering::SeqCst), 0);
    assert_eq!(
        *files.paths.lock().expect("paths"),
        [
            "a",
            "b",
            "projects/c",
            "projects/d",
            "projects/e",
            "projects/f"
        ]
        .map(|p| root.join(p).join("winter-ext.toml"))
    );
    assert_eq!(snapshot(&root), before);
}

#[test]
fn duplicate_projects_coalesce_and_any_declaration_can_opt_out() {
    for mode in ["none", "winter", "all"] {
        let tree = TempTree::new().expect("tree");
        let root = WorkspaceBuilder::new(&tree)
            .config(&format!(
                r#"
adopt_extensions = "{mode}"
[[standalone_repository]]
name = "both"
[[project_repository]]
name = "both"
load = "lazy"
[[project_repository]]
name = "project"
load = "lazy"
entry = ["first"]
[[project_repository]]
name = "both"
extension = false
entry = ["later"]
[[project_repository]]
name = "project"
load = "eager"
entry = ["second"]
[[project_repository]]
name = "disabled"
[[project_repository]]
name = "disabled"
extension = false
"#
            ))
            .file("projects/project/winter-ext.toml", b"")
            .file("projects/disabled/winter-ext.toml", b"")
            .build()
            .expect("workspace")
            .root;
        let workspace = load_workspace(&OsFiles, &root).expect("configuration");
        let before = snapshot(&root);
        let files = Counting {
            files: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
            paths: Mutex::new(Vec::new()),
        };
        let set = resolve_extensions(&files, &workspace);
        assert_eq!(names(&set.extensions), ["project"]);
        assert_eq!(names(&set.opted_out), ["both", "disabled"]);
        assert_eq!(set.opted_out[0].kind, ExtensionKind::Standalone);
        assert_eq!(set.opted_out[0].load, Some(LoadMode::Lazy));
        assert_eq!(set.opted_out[0].entry.as_ref().unwrap(), &["later"]);
        assert_eq!(set.extensions[0].load, Some(LoadMode::Lazy));
        assert_eq!(set.extensions[0].entry.as_ref().unwrap(), &["first"]);
        assert_eq!(files.files.load(Ordering::SeqCst), 3);
        assert_eq!(files.reads.load(Ordering::SeqCst), 0);
        assert_eq!(
            *files.paths.lock().expect("paths"),
            [
                root.join("both/winter-ext.toml"),
                root.join("projects/project/winter-ext.toml"),
                root.join("projects/disabled/winter-ext.toml"),
            ]
        );
        assert_eq!(snapshot(&root), before);
    }
}

#[test]
fn merged_order_overrides_and_directory_manifests() {
    for mode in ["none", "winter", "all"] {
        let tree = TempTree::new().expect("tree");
        let root = WorkspaceBuilder::new(&tree)
            .config(&format!(
                r#"
adopt_extensions = "{mode}"
[[standalone_repository]]
name = "shared"
load = "eager"
entry = ["standalone"]
[[standalone_repository]]
name = "disabled"
[[project_repository]]
name = "shared"
load = "lazy"
entry = ["project"]
[[project_repository]]
name = "disabled"
extension = false
[[project_repository]]
name = "p"
[[project_repository]]
name = "dir"
"#
            ))
            .file("projects/p/winter-ext.toml", b"")
            .file("feature/dir/winter-ext.toml", b"")
            .build()
            .expect("workspace")
            .root;
        std::fs::create_dir_all(root.join("projects/dir/winter-ext.toml")).expect("directory");
        std::fs::write(
            root.join(".winter/config.local.toml"),
            r#"
[[standalone_repository]]
name = "local"
[[project_repository]]
name = "q"
"#,
        )
        .expect("local config");
        std::fs::create_dir_all(root.join("projects/q")).expect("checkout");
        std::fs::write(root.join("projects/q/winter-ext.toml"), b"").expect("manifest");
        let mut workspace = load_workspace(&OsFiles, &root).expect("configuration");
        let set = resolve_extensions(&OsFiles, &workspace);
        assert_eq!(names(&set.extensions), ["shared", "local", "p", "q"]);
        assert_eq!(names(&set.opted_out), ["disabled"]);
        assert_eq!(set.extensions[0].load, Some(LoadMode::Eager));
        assert_eq!(set.extensions[0].entry.as_ref().unwrap(), &["standalone"]);
        assert_eq!(set.extensions[1].source, root.join("local"));
        assert_eq!(
            set.extensions[1].config_dir,
            root.join(".winter/config/local")
        );
        workspace
            .config
            .standalone_repositories
            .retain(|s| s.common.name != "shared");
        let set = resolve_extensions(&OsFiles, &workspace);
        assert_eq!(names(&set.context_only), ["shared"]);
        assert_eq!(set.context_only[0].kind, ExtensionKind::Project);
        assert_eq!(set.context_only[0].source, root.join("projects/shared"));
        assert_eq!(set.context_only[0].load, Some(LoadMode::Lazy));
    }
}

fn gate(
    config: &str,
    manifests: &[&str],
    name: &str,
    mode: AdoptExtensions,
    kind: Contribution,
) -> bool {
    let tree = TempTree::new().expect("tree");
    let mut builder = WorkspaceBuilder::new(&tree).config(config);
    for manifest in manifests {
        builder = builder.file(manifest, b"");
    }
    let root = builder.build().expect("workspace").root;
    let workspace = load_workspace(&OsFiles, &root).expect("configuration");
    let set = resolve_extensions(&OsFiles, &workspace);
    let extension = set
        .extensions
        .iter()
        .chain(&set.context_only)
        .chain(&set.opted_out)
        .find(|e| e.name == name)
        .expect("member");
    adopts(mode, extension, kind)
}

#[test]
fn the_gate_follows_the_declaration_and_the_manifest_after_resolve() {
    use Contribution::{Agents, Doctor, ExcludeGlobs, Hooks, Lint, Requires, Retraction, Skills};
    let plain = "[[standalone_repository]]\nname = \"s\"\n";
    for kind in [Skills, Agents, ExcludeGlobs] {
        assert!(gate(plain, &[], "s", AdoptExtensions::All, kind));
    }
    for kind in [Hooks, Doctor, Lint, Requires] {
        assert!(!gate(plain, &[], "s", AdoptExtensions::All, kind));
    }
    assert!(!gate(plain, &[], "s", AdoptExtensions::Winter, Hooks));
    for mode in [AdoptExtensions::Winter, AdoptExtensions::All] {
        assert!(gate(plain, &["s/winter-ext.toml"], "s", mode, Hooks));
    }
    let off = "[[standalone_repository]]\nname = \"s\"\nextension = false\n";
    assert!(gate(off, &[], "s", AdoptExtensions::All, Retraction));
    for kind in [Skills, Agents, ExcludeGlobs, Hooks, Doctor, Lint, Requires] {
        assert!(!gate(off, &[], "s", AdoptExtensions::All, kind));
    }
    let project = "[[project_repository]]\nname = \"p\"\nentry = [\"context\"]\n";
    for mode in [AdoptExtensions::Winter, AdoptExtensions::All] {
        assert!(gate(project, &[], "p", mode, Contribution::Context));
        for kind in [Hooks, Skills, Agents] {
            assert!(!gate(project, &[], "p", mode, kind));
        }
    }
}
