use std::io;
use std::path::{Path, PathBuf};

use super::*;
use crate::config_load;
use crate::dashboard::plugin_manifest::FileFailure as PluginFileFailure;
use crate::files::MemoryFiles;

const HOME: &str = "/home/me";
const GRANTS: &str = "/home/me/.config/winter/dashboard.toml";
const GITLAB: &str = "/ws/.winter/plugins/gitlab";
const EXT: &str = "[[project_repository]]\nname = \"ext\"\n";

fn declaration(id: &str, actions: &[&str]) -> String {
    let mut text = format!("version = 1\nid = \"{id}\"\n");
    for action in actions {
        text.push_str(&format!(
            "[[actions]]\nid = \"{action}\"\ntitle = \"Title\"\nkey = \"x\"\nscopes = [\"workspace\"]\n\
             mode = \"terminal\"\ncommand = [\"program\"]\n"
        ));
    }
    text
}

fn homes(own: Option<&str>) -> Homes {
    Homes {
        own: own.map(PathBuf::from),
        user: |_| None,
    }
}

fn base(config: &str) -> MemoryFiles {
    MemoryFiles::default().with("/ws/.winter/config.toml", config.as_bytes())
}

fn registry(files: &MemoryFiles, home: Option<&str>) -> PluginRegistry {
    let workspace = config_load::load(files, Path::new("/ws")).expect("a workspace");
    resolve_plugins(files, &homes(home), &workspace)
}

fn grant(workspace: &str, directory: &str, id: &str) -> String {
    format!("[[enable]]\nworkspace = \"{workspace}\"\ndirectory = \"{directory}\"\nid = \"{id}\"\n")
}

fn only(registry: &PluginRegistry) -> &PluginSource {
    assert_eq!(registry.sources().len(), 1, "{:?}", registry.sources());
    &registry.sources()[0]
}

fn personal(files: MemoryFiles, id: &str) -> MemoryFiles {
    files.with(
        &format!("{HOME}/.config/winter/plugins/{id}/winter-plugin.toml"),
        declaration(id, &["open"]).as_bytes(),
    )
}

fn workspace_plugin(files: MemoryFiles, id: &str) -> MemoryFiles {
    files.with(
        &format!("/ws/.winter/plugins/{id}/winter-plugin.toml"),
        declaration(id, &["open"]).as_bytes(),
    )
}

/// A workspace holding only the plugin `gitlab`, with `grants` as the grant file when given.
fn gitlab(grants: Option<&[u8]>) -> MemoryFiles {
    let files = workspace_plugin(base(""), "gitlab");
    match grants {
        Some(grants) => files.with(GRANTS, grants),
        None => files,
    }
}

fn state_of(files: &MemoryFiles) -> SourceState {
    only(&registry(files, Some(HOME))).state.clone()
}

#[test]
fn a_personal_source_is_enabled_by_being_installed() {
    let registry = registry(&personal(base(""), "nvim"), Some(HOME));
    let source = only(&registry);
    assert_eq!(source.kind, SourceKind::Personal);
    assert_eq!(source.state, SourceState::Enabled);
    assert_eq!(source.id.as_deref(), Some("nvim"));
    assert_eq!(source.actions.len(), 1);
    assert_eq!(*registry.grants(), GrantStatus::Absent);
}

#[test]
fn a_symlinked_personal_source_is_registered_under_its_canonical_directory() {
    let files = base("")
        .link(&format!("{HOME}/.config/winter/plugins/nvim"), "/dots/nvim")
        .with(
            "/dots/nvim/winter-plugin.toml",
            declaration("nvim", &[]).as_bytes(),
        );
    let registry = registry(&files, Some(HOME));
    let source = only(&registry);
    assert_eq!(source.state, SourceState::Enabled);
    assert_eq!(source.directory, Path::new("/dots/nvim"));
    assert_eq!(
        source.declared,
        Path::new("/home/me/.config/winter/plugins/nvim")
    );
}

#[test]
fn no_home_means_no_personal_sources_and_no_grants() {
    let files = personal(
        gitlab(Some(grant("/ws", GITLAB, "gitlab").as_bytes())),
        "nvim",
    );
    let registry = registry(&files, None);
    let source = only(&registry);
    assert_eq!(source.kind, SourceKind::Workspace);
    assert_eq!(source.state, SourceState::NotGranted);
    assert_eq!(*registry.grants(), GrantStatus::Absent);
}

#[test]
fn a_workspace_source_is_enabled_only_by_an_exact_grant() {
    assert_eq!(state_of(&gitlab(None)), SourceState::NotGranted);
    assert_eq!(
        state_of(&gitlab(Some(grant("/ws", GITLAB, "gitlab").as_bytes()))),
        SourceState::Enabled
    );
    for wrong in [
        grant("/other", GITLAB, "gitlab"),
        grant("/ws", "/ws/.winter/plugins/other", "gitlab"),
        grant("/ws", GITLAB, "other"),
        // Grant strings are literal: a trailing slash or a dot part names another place.
        grant("/ws/", GITLAB, "gitlab"),
        grant("/ws", "/ws/.winter/plugins/./gitlab", "gitlab"),
    ] {
        assert_eq!(
            state_of(&gitlab(Some(wrong.as_bytes()))),
            SourceState::NotGranted,
            "{wrong}"
        );
    }
}

#[test]
fn a_grant_naming_a_link_does_not_enable_what_the_link_leads_to() {
    let files = base("")
        .link(GITLAB, "/elsewhere/gitlab")
        .with(
            "/elsewhere/gitlab/winter-plugin.toml",
            declaration("gitlab", &[]).as_bytes(),
        )
        .with(GRANTS, grant("/ws", GITLAB, "gitlab").as_bytes());
    let registry = registry(&files, Some(HOME));
    let source = only(&registry);
    assert_eq!(source.directory, Path::new("/elsewhere/gitlab"));
    assert_eq!(source.state, SourceState::NotGranted);
}

#[test]
fn a_malformed_grant_file_grants_nothing() {
    let valid = grant("/ws", GITLAB, "gitlab");
    let record = |body: &str| format!("{valid}[[enable]]\n{body}");
    let fault = |index, key: &str, problem| GrantFault::Record {
        index,
        key: key.into(),
        problem,
    };
    let cases = [
        (
            format!("{valid}this is = not [ toml\n"),
            GrantFault::Syntax { line: 5 },
        ),
        (
            format!("other = 1\n{valid}"),
            GrantFault::UnknownKey {
                key: "other".into(),
            },
        ),
        ("enable = 3\n".to_owned(), GrantFault::EnableShape),
        (
            record("workspace = \"/ws\"\ndirectory = \"/d\"\n"),
            fault(2, "id", RecordProblem::Missing),
        ),
        (
            record("workspace = 1\ndirectory = \"/d\"\nid = \"a\"\n"),
            fault(2, "workspace", RecordProblem::WrongType),
        ),
        (
            record("workspace = \"/ws\"\ndirectory = \"/d\"\nid = \"a\"\nnote = \"x\"\n"),
            fault(2, "note", RecordProblem::Unknown),
        ),
        (
            record("workspace = \"ws\"\ndirectory = \"/d\"\nid = \"a\"\n"),
            fault(2, "workspace", RecordProblem::Relative),
        ),
        (
            record("workspace = \"/ws\"\ndirectory = \"d\"\nid = \"a\"\n"),
            fault(2, "directory", RecordProblem::Relative),
        ),
        (
            record("workspace = \"/ws\"\ndirectory = \"/d\"\nid = \"A\"\n"),
            fault(2, "id", RecordProblem::InvalidId),
        ),
    ];
    for (text, expected) in cases {
        // The valid record in the same file is not applied either.
        let registry = registry(&gitlab(Some(text.as_bytes())), Some(HOME));
        assert_eq!(
            *registry.grants(),
            GrantStatus::Malformed(expected),
            "{text}"
        );
        assert_eq!(only(&registry).state, SourceState::NotGranted, "{text}");
    }
}

#[test]
fn an_unreadable_or_non_text_grant_file_grants_nothing() {
    let unreadable = gitlab(None).failing(GRANTS, io::ErrorKind::PermissionDenied);
    let found = registry(&unreadable, Some(HOME));
    assert_eq!(
        *found.grants(),
        GrantStatus::Malformed(GrantFault::Unreadable)
    );
    assert_eq!(only(&found).state, SourceState::NotGranted);

    let found = registry(&gitlab(Some(&[0xff, 0xfe])), Some(HOME));
    assert_eq!(*found.grants(), GrantStatus::Malformed(GrantFault::NotUtf8));
}

#[test]
fn a_missing_grant_file_is_absent_and_a_read_one_counts_its_records() {
    assert_eq!(
        *registry(&gitlab(None), Some(HOME)).grants(),
        GrantStatus::Absent
    );
    let files = gitlab(Some(grant("/ws", GITLAB, "gitlab").as_bytes()));
    assert_eq!(
        *registry(&files, Some(HOME)).grants(),
        GrantStatus::Read { records: 1 }
    );
}

fn extension_files(config: &str, manifest: bool) -> MemoryFiles {
    let files = base(config)
        .with(
            "/ws/projects/ext/winter-plugin.toml",
            declaration("ext", &["run"]).as_bytes(),
        )
        // An environment's worktree of the same project holds another declaration, which is never read.
        .with(
            "/ws/alpha/ext/winter-plugin.toml",
            declaration("worktree", &["run"]).as_bytes(),
        )
        .with(GRANTS, grant("/ws", "/ws/projects/ext", "ext").as_bytes());
    if manifest {
        files.with("/ws/projects/ext/winter-ext.toml", b"")
    } else {
        files
    }
}

#[test]
fn an_extension_source_is_the_project_checkout_and_needs_a_grant() {
    let ungranted = extension_files(EXT, true).with(GRANTS, b"");
    let found = registry(&ungranted, Some(HOME));
    let source = only(&found);
    assert_eq!(source.kind, SourceKind::Extension);
    assert_eq!(source.owner.as_deref(), Some("ext"));
    assert_eq!(source.directory, Path::new("/ws/projects/ext"));
    assert_eq!(source.id.as_deref(), Some("ext"));
    assert_eq!(source.state, SourceState::NotGranted);

    let found = registry(&extension_files(EXT, true), Some(HOME));
    let source = only(&found);
    assert_eq!(source.state, SourceState::Enabled);
    assert_eq!(source.id.as_deref(), Some("ext"));
}

#[test]
fn an_extension_adoption_refuses_is_listed_with_its_reason_and_never_enabled() {
    let none = format!("adopt_extensions = \"none\"\n{EXT}");
    let lazy = format!("{EXT}load = \"lazy\"\n");
    let opted_out = format!("{EXT}extension = false\n");
    let standalone = "[[standalone_repository]]\nname = \"ext\"\npath = \"projects/ext\"\n";
    let cases = [
        (none, true, AdoptionRefusal::AdoptionOff),
        (
            lazy,
            false,
            AdoptionRefusal::NotAdopted(Membership::ContextOnly),
        ),
        (
            opted_out,
            true,
            AdoptionRefusal::NotAdopted(Membership::OptedOut),
        ),
        (standalone.to_owned(), false, AdoptionRefusal::NoManifest),
    ];
    for (config, manifest, reason) in cases {
        let found = registry(&extension_files(&config, manifest), Some(HOME));
        assert_eq!(only(&found).state, SourceState::Refused(reason), "{config}");
    }
}

#[test]
fn a_refused_extension_never_claims_an_id() {
    let none = format!("adopt_extensions = \"none\"\n{EXT}");
    let files = personal(extension_files(&none, true), "ext");
    let found = registry(&files, Some(HOME));
    assert_eq!(found.sources()[0].state, SourceState::Enabled);
    assert_eq!(
        found.sources()[1].state,
        SourceState::Refused(AdoptionRefusal::AdoptionOff)
    );
}

#[test]
fn a_duplicate_among_trusted_sources_disables_every_claimant() {
    let files = personal(
        gitlab(Some(grant("/ws", GITLAB, "gitlab").as_bytes())),
        "gitlab",
    );
    let found = registry(&files, Some(HOME));
    let personal_dir = PathBuf::from("/home/me/.config/winter/plugins/gitlab");
    assert_eq!(
        found.sources()[0].state,
        SourceState::Duplicate {
            others: vec![PathBuf::from(GITLAB)]
        }
    );
    assert_eq!(
        found.sources()[1].state,
        SourceState::Duplicate {
            others: vec![personal_dir]
        }
    );
    assert!(
        found
            .sources()
            .iter()
            .all(|source| source.actions.is_empty())
    );
}

#[test]
fn an_untrusted_source_never_disables_an_enabled_id() {
    let files = personal(gitlab(None), "gitlab");
    let found = registry(&files, Some(HOME));
    assert_eq!(found.sources()[0].state, SourceState::Enabled);
    assert_eq!(found.sources()[1].state, SourceState::NotGranted);
}

#[test]
fn a_trusted_source_that_fails_still_claims_its_id() {
    let files = personal(base(""), "gitlab").with(
        "/ws/.winter/plugins/gitlab/winter-plugin.toml",
        b"version = 9\nid = \"gitlab\"\n",
    );
    let files = files.with(GRANTS, grant("/ws", GITLAB, "gitlab").as_bytes());
    let found = registry(&files, Some(HOME));
    assert!(found.sources().iter().all(|source| matches!(
        source.state,
        SourceState::Duplicate { ref others } if others.len() == 1
    )));
}

#[test]
fn an_invalid_declaration_is_reported_with_its_failure() {
    let files = base("")
        .with(
            &format!("{HOME}/.config/winter/plugins/broken/winter-plugin.toml"),
            b"not [ toml",
        )
        .with(
            &format!("{HOME}/.config/winter/plugins/named/winter-plugin.toml"),
            declaration("other", &[]).as_bytes(),
        )
        .failing(
            &format!("{HOME}/.config/winter/plugins/locked/winter-plugin.toml"),
            io::ErrorKind::PermissionDenied,
        );
    let found = registry(&files, Some(HOME));
    let states: Vec<_> = found.sources().iter().map(|s| s.state.clone()).collect();
    assert!(matches!(
        &states[0],
        SourceState::Invalid(Unusable::Declaration(failure))
            if matches!(failure.failure, PluginFileFailure::Syntax { .. })
    ));
    assert_eq!(states[1], SourceState::Invalid(Unusable::Unreadable));
    assert!(matches!(
        &states[2],
        SourceState::Invalid(Unusable::Declaration(failure))
            if failure.failure == PluginFileFailure::IdMismatch
    ));
    assert!(
        found
            .sources()
            .iter()
            .all(|source| source.actions.is_empty())
    );
}

#[test]
fn legacy_files_are_found_where_the_old_loader_looked_without_being_read() {
    let files = base(
        "[[standalone_repository]]\nname = \"lib\"\n\n[[project_repository]]\nname = \"ext\"\n",
    )
    // A personal and a workspace plugin directory, a standalone repository with no manifest, an adopted extension.
    .failing(
        &format!("{HOME}/.config/winter/plugins/old/plugin.py"),
        io::ErrorKind::PermissionDenied,
    )
    .with("/ws/.winter/plugins/older/plugin.py", b"raise SystemExit\n")
    .with("/ws/lib/plugin.py", b"")
    .with("/ws/projects/ext/winter-ext.toml", b"")
    .with("/ws/projects/ext/plugin.py", b"")
    // Beside a replacement.
    .with("/ws/.winter/plugins/gitlab/plugin.py", b"");
    let files = workspace_plugin(files, "gitlab");
    let found = registry(&files, Some(HOME));
    let paths: Vec<(String, bool)> = found
        .legacy()
        .iter()
        .filter_map(|row| match row {
            PluginLegacy::File {
                path,
                beside_replacement,
            } => Some((path.display().to_string(), *beside_replacement)),
            PluginLegacy::UnresolvedBinding { .. } => None,
        })
        .collect();
    assert_eq!(
        paths,
        [
            (
                "/home/me/.config/winter/plugins/old/plugin.py".to_owned(),
                false
            ),
            ("/ws/.winter/plugins/gitlab/plugin.py".to_owned(), true),
            ("/ws/.winter/plugins/older/plugin.py".to_owned(), false),
            ("/ws/lib/plugin.py".to_owned(), false),
            ("/ws/projects/ext/plugin.py".to_owned(), false),
        ]
    );
    assert!(
        found
            .legacy()
            .iter()
            .all(|row| row.guide() == MIGRATION_GUIDE)
    );
}

#[test]
fn a_plugin_binding_that_names_no_enabled_action_is_unresolved() {
    let config = "[keybindings.bindings]\n\"plugin.codediff\" = \"x\"\n\"plugin.nvim.open\" = \"o\"\n\
                  \"plugin.nvim.close\" = \"c\"\n\"plugin.gitlab.open\" = \"g\"\n\"focus\" = \"f\"\n";
    let files = workspace_plugin(personal(base(config), "nvim"), "gitlab");
    let found = registry(&files, Some(HOME));
    let unresolved: Vec<(&str, &str)> = found
        .legacy()
        .iter()
        .filter_map(|row| match row {
            PluginLegacy::UnresolvedBinding { id, key } => Some((id.as_str(), key.as_str())),
            PluginLegacy::File { .. } => None,
        })
        .collect();
    assert_eq!(
        unresolved,
        [
            ("plugin.codediff", "\"x\""),
            ("plugin.nvim.close", "\"c\""),
            // gitlab is not granted, so its action resolves nothing.
            ("plugin.gitlab.open", "\"g\""),
        ]
    );
}

#[test]
fn recheck_confirms_a_source_in_place_and_refuses_a_move_or_a_removal() {
    let files = personal(base(""), "nvim");
    let found = registry(&files, Some(HOME));
    let source = only(&found);
    assert_eq!(found.recheck(&files, source), Recheck::Current);

    let retargeted = base("")
        .link(&format!("{HOME}/.config/winter/plugins/nvim"), "/elsewhere")
        .with("/elsewhere/winter-plugin.toml", b"");
    assert_eq!(
        found.recheck(&retargeted, source),
        Recheck::Restart(RestartReason::Moved)
    );

    let removed = base("").dir(&format!("{HOME}/.config/winter/plugins/nvim"));
    assert_eq!(
        found.recheck(&removed, source),
        Recheck::Restart(RestartReason::Removed)
    );
}

#[test]
fn recheck_refuses_a_granted_source_when_the_workspace_root_moved() {
    let config = "[[standalone_repository]]\nname = \"tool\"\npath = \"tool\"\n";
    let files = base(config)
        .link("/ws/tool", "/tool")
        .with("/tool/winter-ext.toml", b"")
        .with(
            "/tool/winter-plugin.toml",
            declaration("tool", &[]).as_bytes(),
        )
        .with(GRANTS, grant("/ws", "/tool", "tool").as_bytes());
    let found = registry(&files, Some(HOME));
    let source = only(&found);
    assert_eq!(source.state, SourceState::Enabled);

    let moved = MemoryFiles::default()
        .link("/ws", "/other")
        .link("/other/tool", "/tool")
        .with("/tool/winter-plugin.toml", b"");
    assert_eq!(
        found.recheck(&moved, source),
        Recheck::Restart(RestartReason::WorkspaceMoved)
    );
}

#[test]
fn a_personal_source_survives_a_workspace_root_that_moved() {
    let files = personal(base(""), "nvim");
    let found = registry(&files, Some(HOME));
    let source = only(&found);
    let moved = MemoryFiles::default().link("/ws", "/other").with(
        &format!("{HOME}/.config/winter/plugins/nvim/winter-plugin.toml"),
        b"",
    );
    assert_eq!(found.recheck(&moved, source), Recheck::Current);
}

#[test]
fn an_enabled_source_keeps_its_observers_and_a_duplicate_one_keeps_none() {
    let observer = "[[observations]]\nid = \"mr\"\nscopes = [\"worktree\", \"environment\"]\n\
        command = [\"program\"]\n[[observations]]\nid = \"all\"\nscopes = [\"workspace\"]\n\
        command = [\"program\"]\n";
    let file = format!("{HOME}/.config/winter/plugins/nvim/winter-plugin.toml");
    let text = declaration("nvim", &[]) + observer;
    let files = base("").with(&file, text.as_bytes());
    let enabled = registry(&files, Some(HOME));
    let observations = &only(&enabled).observations;
    assert_eq!(observations.len(), 1);
    assert_eq!(observations[0].id, "mr");
    assert_eq!(
        observations[0].scopes,
        [Scope::Worktree, Scope::Environment]
    );

    let files = workspace_plugin(files, "nvim").with(
        GRANTS,
        grant("/ws", "/ws/.winter/plugins/nvim", "nvim").as_bytes(),
    );
    let duplicated = registry(&files, Some(HOME));
    assert_eq!(duplicated.sources().len(), 2);
    for source in duplicated.sources() {
        assert!(source.observations.is_empty());
    }
}
