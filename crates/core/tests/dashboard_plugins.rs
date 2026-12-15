//! Plugin source resolution over real files in an isolated tree.
//!
//! Resolution takes a file port, the home directories, and the launch workspace, and no program port, so nothing a
//! declaration names can start.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use winter_workspace_core::{
    GrantFault, GrantStatus, Homes, OsFiles, PluginLegacy, PluginRegistry, PluginSource, Recheck,
    RestartReason, SourceState, Workspace, load_workspace, resolve_plugins,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder};

fn declaration(id: &str) -> String {
    format!(
        "version = 1\nid = \"{id}\"\n[[actions]]\nid = \"open\"\ntitle = \"Open\"\nkey = \"o\"\n\
         scopes = [\"workspace\"]\nmode = \"terminal\"\ncommand = [\"/bin/sh\", \"-c\", \"touch ran\"]\n"
    )
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().expect("a parent")).expect("directories");
    fs::write(path, text).expect("file");
}

fn homes(tree: &TempTree) -> Homes {
    Homes {
        own: Some(tree.root().join("home")),
        user: |_| None,
    }
}

fn config_dir(tree: &TempTree) -> PathBuf {
    tree.root().join("home/.config/winter")
}

fn first(tree: &TempTree) -> Workspace {
    let root = WorkspaceBuilder::new(tree)
        .config("")
        .build()
        .expect("workspace")
        .root;
    load_workspace(&OsFiles, &root).expect("loaded workspace")
}

/// A second workspace in the same tree, with the configuration `config`.
fn second(tree: &TempTree, config: &str) -> Workspace {
    let root = tree.root().join("second");
    write(&root.join(".winter/config.toml"), config);
    load_workspace(&OsFiles, &root).expect("loaded workspace")
}

fn resolve(tree: &TempTree, workspace: &Workspace) -> PluginRegistry {
    resolve_plugins(&OsFiles, &homes(tree), workspace)
}

fn grant(workspace: &Path, directory: &Path, id: &str) -> String {
    format!(
        "[[enable]]\nworkspace = \"{}\"\ndirectory = \"{}\"\nid = \"{id}\"\n",
        workspace.display(),
        directory.display()
    )
}

fn by_id<'r>(registry: &'r PluginRegistry, id: &str) -> Vec<&'r PluginSource> {
    registry
        .sources()
        .iter()
        .filter(|source| source.id.as_deref() == Some(id))
        .collect()
}

#[test]
fn two_workspaces_share_a_personal_source_and_see_it_in_both() {
    let tree = TempTree::new().expect("tree");
    write(
        &config_dir(&tree).join("plugins/nvim/winter-plugin.toml"),
        &declaration("nvim"),
    );
    for workspace in [first(&tree), second(&tree, "")] {
        let registry = resolve(&tree, &workspace);
        let sources = by_id(&registry, "nvim");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].state, SourceState::Enabled);
    }
}

#[test]
fn a_grant_enables_only_the_workspace_and_directory_it_names() {
    let tree = TempTree::new().expect("tree");
    let one = first(&tree);
    let two = second(&tree, "");
    for workspace in [&one, &two] {
        write(
            &workspace
                .root
                .join(".winter/plugins/gitlab/winter-plugin.toml"),
            &declaration("gitlab"),
        );
    }
    write(
        &config_dir(&tree).join("dashboard.toml"),
        &grant(
            &one.root,
            &one.root.join(".winter/plugins/gitlab"),
            "gitlab",
        ),
    );
    let granted = resolve(&tree, &one);
    assert_eq!(by_id(&granted, "gitlab")[0].state, SourceState::Enabled);
    let other = resolve(&tree, &two);
    assert_eq!(by_id(&other, "gitlab")[0].state, SourceState::NotGranted);
}

#[test]
fn a_symlink_retarget_never_enables_the_new_target_and_recheck_refuses_it() {
    let tree = TempTree::new().expect("tree");
    let workspace = first(&tree);
    let real = tree.root().join("dots/nvim");
    let other = tree.root().join("dots/other");
    write(&real.join("winter-plugin.toml"), &declaration("nvim"));
    write(&other.join("winter-plugin.toml"), &declaration("nvim"));
    let link = config_dir(&tree).join("plugins/nvim");
    fs::create_dir_all(link.parent().expect("parent")).expect("plugins");
    symlink(&real, &link).expect("link");

    let registry = resolve(&tree, &workspace);
    let source = by_id(&registry, "nvim")[0].clone();
    assert_eq!(source.directory, real);
    assert_eq!(registry.recheck(&OsFiles, &source), Recheck::Current);

    fs::remove_file(&link).expect("unlink");
    symlink(&other, &link).expect("relink");
    assert_eq!(
        registry.recheck(&OsFiles, &source),
        Recheck::Restart(RestartReason::Moved)
    );

    // A grant for a link's old target does not follow the link to its new one.
    let workspace_plugin = workspace.root.join(".winter/plugins/gitlab");
    fs::create_dir_all(workspace_plugin.parent().expect("parent")).expect("plugins");
    symlink(&real, &workspace_plugin).expect("link");
    write(
        &config_dir(&tree).join("dashboard.toml"),
        &grant(&workspace.root, &workspace_plugin, "gitlab"),
    );
    let registry = resolve(&tree, &workspace);
    let gitlab = registry
        .sources()
        .iter()
        .find(|source| source.declared == workspace_plugin)
        .expect("gitlab source");
    assert_eq!(gitlab.state, SourceState::NotGranted);
}

#[test]
fn recheck_refuses_a_removed_declaration() {
    let tree = TempTree::new().expect("tree");
    let workspace = first(&tree);
    let file = config_dir(&tree).join("plugins/nvim/winter-plugin.toml");
    write(&file, &declaration("nvim"));
    let registry = resolve(&tree, &workspace);
    let source = by_id(&registry, "nvim")[0].clone();
    fs::remove_file(&file).expect("remove");
    assert_eq!(
        registry.recheck(&OsFiles, &source),
        Recheck::Restart(RestartReason::Removed)
    );
}

#[test]
fn a_duplicate_id_disables_every_trusted_claimant() {
    let tree = TempTree::new().expect("tree");
    let workspace = first(&tree);
    let local = workspace.root.join(".winter/plugins/nvim");
    write(&local.join("winter-plugin.toml"), &declaration("nvim"));
    write(
        &config_dir(&tree).join("plugins/nvim/winter-plugin.toml"),
        &declaration("nvim"),
    );
    let ungranted = resolve(&tree, &workspace);
    let states: Vec<_> = by_id(&ungranted, "nvim")
        .iter()
        .map(|s| s.state.clone())
        .collect();
    assert_eq!(states, [SourceState::Enabled, SourceState::NotGranted]);

    write(
        &config_dir(&tree).join("dashboard.toml"),
        &grant(&workspace.root, &local, "nvim"),
    );
    let granted = resolve(&tree, &workspace);
    let sources = by_id(&granted, "nvim");
    assert_eq!(sources.len(), 2);
    assert!(sources.iter().all(|source| matches!(
        source.state,
        SourceState::Duplicate { ref others } if others.len() == 1
    )));
    assert!(sources.iter().all(|source| source.actions.is_empty()));
}

#[test]
fn a_missing_home_and_a_malformed_grant_file_enable_nothing_extra() {
    let tree = TempTree::new().expect("tree");
    let workspace = first(&tree);
    let local = workspace.root.join(".winter/plugins/gitlab");
    write(&local.join("winter-plugin.toml"), &declaration("gitlab"));
    write(
        &config_dir(&tree).join("plugins/nvim/winter-plugin.toml"),
        &declaration("nvim"),
    );
    write(
        &config_dir(&tree).join("dashboard.toml"),
        &format!(
            "{}[[enable]]\nworkspace = \"relative\"\n",
            grant(&workspace.root, &local, "gitlab")
        ),
    );

    let malformed = resolve(&tree, &workspace);
    assert!(matches!(
        malformed.grants(),
        GrantStatus::Malformed(GrantFault::Record { index: 2, .. })
    ));
    assert_eq!(
        by_id(&malformed, "gitlab")[0].state,
        SourceState::NotGranted
    );
    assert_eq!(by_id(&malformed, "nvim")[0].state, SourceState::Enabled);

    let homeless = Homes {
        own: None,
        user: |_| None,
    };
    let registry = resolve_plugins(&OsFiles, &homeless, &workspace);
    assert!(by_id(&registry, "nvim").is_empty());
    assert_eq!(by_id(&registry, "gitlab")[0].state, SourceState::NotGranted);
    assert_eq!(*registry.grants(), GrantStatus::Absent);
}

#[test]
fn a_legacy_plugin_is_reported_without_being_read() {
    let tree = TempTree::new().expect("tree");
    let workspace = {
        let root = WorkspaceBuilder::new(&tree)
            .config("[[standalone_repository]]\nname = \"lib\"\n")
            .build()
            .expect("workspace")
            .root;
        load_workspace(&OsFiles, &root).expect("loaded workspace")
    };
    let legacy = [
        config_dir(&tree).join("plugins/old/plugin.py"),
        workspace.root.join(".winter/plugins/older/plugin.py"),
        workspace.root.join("lib/plugin.py"),
    ];
    for path in &legacy {
        write(path, "raise SystemExit\n");
        // The file cannot be read: detection must not try.
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).expect("mode");
    }
    let registry = resolve(&tree, &workspace);
    let found: Vec<&Path> = registry
        .legacy()
        .iter()
        .filter_map(|row| match row {
            PluginLegacy::File { path, .. } => Some(path.as_path()),
            PluginLegacy::UnresolvedBinding { .. } => None,
        })
        .collect();
    assert_eq!(found.len(), 3);
    for path in &legacy {
        assert!(found.contains(&path.as_path()), "{}", path.display());
    }
}
