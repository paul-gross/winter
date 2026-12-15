use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use serde_json::json;

use super::*;
use crate::dashboard::collect::Following;
use crate::files::MemoryFiles;
use crate::status::WorktreeRow;

const CONFIG: &str = "main_branch = \"main\"\n\
    [[project_repository]]\nname = \"api\"\nmain_branch = \"develop\"\n\
    [[project_repository]]\nname = \"web\"\n\
    [[project_repository]]\nname = \"docs\"\n\
    [[standalone_repository]]\nname = \"lib\"\n";

fn workspace() -> Loaded {
    let files = MemoryFiles::default().with("/ws/.winter/config.toml", CONFIG.as_bytes());
    config_load::load(&files, Path::new("/ws")).expect("a workspace")
}

fn bytes(text: &str) -> Option<Vec<u8>> {
    Some(text.as_bytes().to_vec())
}

fn probed(repo: &str, branch: Option<&str>, head: Option<&str>) -> Read<Probed> {
    Read::Ok(Probed {
        unborn: head.is_none(),
        identity: HeadIdentity {
            branch: branch.and_then(bytes),
            upstream: branch.map(|branch| format!("origin/{branch}").into_bytes()),
            head: head.and_then(bytes),
        },
        row: WorktreeRow {
            repo: repo.to_owned(),
            branch: branch.map(str::to_owned),
            upstream: None,
            ahead: 0,
            behind: 0,
            tracking_ahead: 0,
            tracking_behind: 0,
            tracking_ref_present: false,
            staged: 0,
            unstaged: 0,
            untracked: 0,
            dirty: 0,
            last_commit_subject: None,
            pinned: false,
            main_branch: "main".to_owned(),
            nested: None,
        },
    })
}

fn alpha(cells: Vec<Read<Probed>>) -> EnvironmentRead {
    EnvironmentRead {
        name: "alpha".to_owned(),
        state: EnvState::Read {
            cells,
            following: Following {
                branch: None,
                others: 0,
            },
        },
    }
}

fn all_present() -> EnvironmentRead {
    alpha(vec![
        probed("api", Some("topic"), Some("a1")),
        probed("web", Some("topic"), Some("b2")),
        probed("docs", Some("topic"), Some("c3")),
    ])
}

fn web() -> FocusIdentity {
    FocusIdentity::Worktree {
        environment: "alpha".into(),
        repository: "web".into(),
    }
}

fn table(name: &str, kind: TableTarget) -> FocusIdentity {
    FocusIdentity::Table {
        name: name.into(),
        kind,
    }
}

#[test]
fn the_chain_of_each_focus_runs_from_most_to_least_specific() {
    use Scope::{Environment, Standalone, Workspace, Worktree};
    assert_eq!(web().scopes(true), [Worktree, Environment, Workspace]);
    assert_eq!(web().scopes(false), [Environment, Workspace]);
    assert_eq!(
        FocusIdentity::Environment {
            environment: "alpha".into()
        }
        .scopes(false),
        [Environment, Workspace]
    );
    assert_eq!(
        table("lib", TableTarget::Standalone).scopes(false),
        [Standalone, Workspace]
    );
    assert_eq!(table("ws", TableTarget::Root).scopes(false), [Workspace]);
    assert_eq!(
        table("product", TableTarget::Implicit).scopes(false),
        [Workspace]
    );
    assert_eq!(FocusIdentity::Workspace.scopes(false), [Workspace]);
    assert!(FocusIdentity::None.scopes(true).is_empty());
}

#[test]
fn the_most_specific_declared_scope_wins_and_none_declared_is_none() {
    use Scope::{Environment, Standalone, Workspace, Worktree};
    let chain = web().scopes(true);
    assert_eq!(
        resolve_scope(&[Workspace, Environment, Worktree], &chain),
        Some(Worktree)
    );
    assert_eq!(
        resolve_scope(&[Workspace, Environment], &chain),
        Some(Environment)
    );
    assert_eq!(resolve_scope(&[Standalone], &chain), None);
    assert_eq!(resolve_scope(&[Worktree], &web().scopes(false)), None);
}

#[test]
fn a_worktree_projects_the_environment_in_configuration_order() {
    let context =
        project(&workspace(), Some(&all_present()), &web(), Scope::Worktree).expect("a context");

    assert_eq!(
        context.to_json(),
        json!({
            "version": 1,
            "workspace": {"root": "/ws", "main_branch": "main"},
            "selection": {
                "scope": "worktree",
                "environment": {
                    "name": "alpha",
                    "path": "/ws/alpha",
                    "worktrees": [
                        {"name": "api", "path": "/ws/alpha/api", "main_branch": "develop",
                         "branch": "topic", "upstream": "origin/topic", "head": "a1"},
                        {"name": "web", "path": "/ws/alpha/web", "main_branch": "main",
                         "branch": "topic", "upstream": "origin/topic", "head": "b2"},
                        {"name": "docs", "path": "/ws/alpha/docs", "main_branch": "main",
                         "branch": "topic", "upstream": "origin/topic", "head": "c3"},
                    ],
                },
                "repository": {"name": "web", "path": "/ws/alpha/web", "main_branch": "main",
                               "branch": "topic", "upstream": "origin/topic", "head": "b2"},
            },
        })
    );
}

#[test]
fn detached_and_unborn_heads_are_valid_nulls() {
    let mut detached = probed("web", None, Some("b2"));
    if let Read::Ok(probed) = &mut detached {
        probed.identity.upstream = None;
    }
    let read = alpha(vec![
        probed("api", Some("topic"), None),
        detached,
        Read::Absent,
    ]);

    let Selection::Environment(environment) =
        project(&workspace(), Some(&read), &web(), Scope::Environment)
            .expect("a context")
            .selection
    else {
        panic!("an environment selection");
    };

    assert_eq!(environment.worktrees.len(), 2, "the absent one is omitted");
    assert_eq!(environment.worktrees[0].head, None);
    assert_eq!(environment.worktrees[1].branch, None);
    assert_eq!(environment.worktrees[1].upstream, None);
    assert_eq!(environment.worktrees[1].head.as_deref(), Some("b2"));
}

#[test]
fn an_absent_worktree_selects_its_environment_and_refuses_the_worktree_scope() {
    let read = alpha(vec![
        probed("api", Some("topic"), Some("a1")),
        Read::Absent,
        probed("docs", Some("topic"), Some("c3")),
    ]);

    assert_eq!(
        project(&workspace(), Some(&read), &web(), Scope::Worktree),
        Err(Refusal::Missing {
            target: "alpha/web".into()
        })
    );
    let Selection::Environment(environment) =
        project(&workspace(), Some(&read), &web(), Scope::Environment)
            .expect("a context")
            .selection
    else {
        panic!("an environment selection");
    };
    let names: Vec<_> = environment
        .worktrees
        .iter()
        .map(|member| member.repository.name.as_str())
        .collect();
    assert_eq!(names, ["api", "docs"]);
}

#[test]
fn an_unreadable_member_or_listing_refuses_every_scope_that_carries_the_list() {
    let incomplete = Err(Refusal::IncompleteInventory {
        environment: "alpha".into(),
    });
    let read = alpha(vec![
        probed("api", Some("topic"), Some("a1")),
        probed("web", Some("topic"), Some("b2")),
        Read::Unreadable,
    ]);
    assert_eq!(
        project(&workspace(), Some(&read), &web(), Scope::Worktree).map(|_| ()),
        incomplete
    );
    assert_eq!(
        project(&workspace(), Some(&read), &web(), Scope::Environment).map(|_| ()),
        incomplete
    );
    let unlisted = EnvironmentRead {
        name: "alpha".into(),
        state: EnvState::Unreadable,
    };
    assert_eq!(
        project(&workspace(), Some(&unlisted), &web(), Scope::Environment).map(|_| ()),
        incomplete
    );
    assert!(project(&workspace(), None, &web(), Scope::Workspace).is_ok());
}

#[test]
fn the_selected_worktree_that_is_unreadable_is_unreadable_not_a_null() {
    let read = alpha(vec![
        probed("api", Some("topic"), Some("a1")),
        Read::Unreadable,
        probed("docs", Some("topic"), Some("c3")),
    ]);

    assert_eq!(
        project(&workspace(), Some(&read), &web(), Scope::Worktree).map(|_| ()),
        Err(Refusal::Unreadable {
            target: "alpha/web".into()
        })
    );
}

#[test]
fn a_value_that_is_not_utf8_is_unavailable_never_lossy() {
    let mut read = all_present();
    if let EnvState::Read { cells, .. } = &mut read.state
        && let Read::Ok(probed) = &mut cells[0]
    {
        probed.identity.branch = Some(OsStr::from_bytes(b"caf\xe9").as_bytes().to_vec());
    }

    let refused = project(&workspace(), Some(&read), &web(), Scope::Worktree);

    assert!(
        matches!(refused, Err(Refusal::Unavailable { .. })),
        "{refused:?}"
    );
}

#[test]
fn a_standalone_is_its_declared_name_and_absolute_path() {
    let context = project(
        &workspace(),
        None,
        &table("lib", TableTarget::Standalone),
        Scope::Standalone,
    )
    .expect("a context");

    assert_eq!(
        context.to_json()["selection"],
        json!({"scope": "standalone",
               "repository": {"name": "lib", "path": "/ws/lib", "main_branch": "main"}})
    );
}

#[test]
fn an_implicit_repository_is_never_a_standalone() {
    let refused = project(
        &workspace(),
        None,
        &table("product", TableTarget::Implicit),
        Scope::Standalone,
    );

    assert!(matches!(refused, Err(Refusal::Unavailable { .. })));
    assert_eq!(
        project(
            &workspace(),
            None,
            &table("product", TableTarget::Implicit),
            Scope::Workspace
        )
        .expect("a context")
        .selection,
        Selection::Workspace
    );
}

#[test]
fn an_environment_read_of_another_environment_is_changed_not_substituted() {
    let mut read = all_present();
    read.name = "beta".into();

    assert!(matches!(
        project(&workspace(), Some(&read), &web(), Scope::Worktree),
        Err(Refusal::Changed { .. })
    ));
}
