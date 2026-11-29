//! Allocating and releasing env indexes in the state file of a fixture workspace, through the real file port.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Barrier;
use std::thread;

use winter_workspace_core::{
    AllocateError, Allocation, ConfigError, EnvIndexError, FileCause, OsFiles, allocate_env,
    release,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder, snapshot};

/// With one alias and forty slots, the alias is at 1, the buffer at 2, and the band is 3..=40.
const ENVS: u32 = 40;

/// A state file with a comment and a top-level key beside the registry.
const ANNOTATED: &str = "\
# kept by hand
note = \"keep\"

[env_index]
zed = 7 # the oldest
abe = 5

[other]
flag = true
";

fn aliases() -> Vec<String> {
    vec!["one".to_owned()]
}

fn workspace(tree: &TempTree, state: Option<&str>) -> PathBuf {
    let builder = WorkspaceBuilder::new(tree).config("# workspace\n");
    match state {
        Some(state) => builder.state(state),
        None => builder,
    }
    .build()
    .expect("a workspace")
    .root
}

fn state_path(root: &Path) -> PathBuf {
    root.join(".winter/state.toml")
}

fn state(root: &Path) -> String {
    std::fs::read_to_string(state_path(root)).expect("a state file")
}

fn allocate(root: &Path, name: &str) -> Result<Allocation, AllocateError> {
    allocate_env(&OsFiles, root, name, &aliases(), ENVS, &mut |from, to| {
        panic!("{name} was reported as moved from {from} to {to}")
    })
}

fn index_of(allocation: &Allocation) -> i64 {
    match *allocation {
        Allocation::Recorded { index } | Allocation::New { index } => index,
        Allocation::Moved { to, .. } => to,
    }
}

/// The names of the registry table of the state file of `root`, in file order, with their indexes.
fn entries(root: &Path) -> Vec<(String, i64)> {
    let document = toml::from_str::<toml::Table>(&state(root)).expect("TOML");
    document["env_index"]
        .as_table()
        .expect("a table")
        .iter()
        .map(|(name, index)| (name.clone(), index.as_integer().expect("an integer")))
        .collect()
}

fn names(root: &Path) -> Vec<String> {
    entries(root).into_iter().map(|(name, _)| name).collect()
}

#[test]
fn a_new_name_is_recorded_last_and_everything_else_is_kept() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = workspace(&tree, Some(ANNOTATED));

    let allocation = allocate(&root, "new").expect("an index");

    let Allocation::New { index } = allocation else {
        panic!("expected a new index, got {allocation:?}");
    };
    assert_eq!(
        state(&root),
        ANNOTATED.replace("abe = 5\n", &format!("abe = 5\nnew = {index}\n"))
    );
}

#[test]
fn a_release_removes_the_entry_and_keeps_everything_else() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = workspace(&tree, Some(ANNOTATED));

    let released = release(&OsFiles, &root, "abe").expect("a release");

    assert_eq!(released, Some(5));
    assert_eq!(state(&root), ANNOTATED.replace("abe = 5\n", ""));
}

#[test]
fn a_recorded_name_leaves_the_file_as_it_was() {
    let tree = TempTree::new().expect("an isolated tree");
    // An inline table that a write would turn into a standard one, so a rewrite shows.
    let root = workspace(&tree, Some("env_index={zed=7}\n"));
    let before = snapshot(&root);

    let allocation = allocate(&root, "zed").expect("an index");

    assert_eq!(allocation, Allocation::Recorded { index: 7 });
    assert_eq!(snapshot(&root), before);
}

#[test]
fn an_inline_registry_is_written_back_as_a_standard_table() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = workspace(
        &tree,
        Some("# above\nenv_index = { zed = 7, odd = \"x\" } # beside\nnote = 1\n"),
    );

    let index = index_of(&allocate(&root, "new").expect("an index"));

    let written = state(&root);
    assert!(
        written.contains("# above\n[env_index] # beside\n"),
        "{written}"
    );
    let document = toml::from_str::<toml::Table>(&written).expect("TOML");
    assert_eq!(document["note"].as_integer(), Some(1));
    let registry = document["env_index"].as_table().expect("a table");
    assert_eq!(
        registry.keys().collect::<Vec<_>>(),
        ["zed", "odd", "new"],
        "{written}"
    );
    assert_eq!(registry["zed"].as_integer(), Some(7));
    assert_eq!(registry["odd"].as_str(), Some("x"));
    assert_eq!(registry["new"].as_integer(), Some(index));
}

#[test]
fn a_release_writes_an_inline_registry_back_as_a_standard_table() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = workspace(&tree, Some("env_index = { zed = 7, abe = 5 }\n"));

    release(&OsFiles, &root, "zed").expect("a release");

    assert!(
        state(&root).starts_with("[env_index]\n"),
        "{}",
        state(&root)
    );
    assert_eq!(entries(&root), [("abe".to_owned(), 5)]);
}

#[test]
fn an_env_index_that_is_no_table_is_replaced_by_a_standard_table() {
    for old in ["env_index = 3\n", "[[env_index]]\nzed = 7\n"] {
        let tree = TempTree::new().expect("an isolated tree");
        let root = workspace(&tree, Some(old));

        let index = index_of(&allocate(&root, "new").expect("an index"));

        assert_eq!(
            state(&root),
            format!("[env_index]\nnew = {index}\n"),
            "{old}"
        );
    }
}

#[test]
fn a_byte_order_mark_is_kept() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = workspace(&tree, Some("\u{feff}[env_index]\nzed = 7\n"));

    release(&OsFiles, &root, "zed").expect("a release");

    assert_eq!(state(&root), "\u{feff}[env_index]\n");
}

#[test]
fn a_missing_state_file_is_created_holding_the_one_entry() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = workspace(&tree, None);

    let allocation = allocate(&root, "one").expect("an index");

    assert_eq!(allocation, Allocation::New { index: 1 });
    assert_eq!(state(&root), "[env_index]\none = 1\n");
}

#[test]
fn a_moved_alias_is_reported_once_before_the_file_changes_and_stays_in_its_place() {
    let tree = TempTree::new().expect("an isolated tree");
    let before = "[env_index]\none = 9 # moved\nzed = 7\n";
    let root = workspace(&tree, Some(before));
    let mut calls = Vec::new();

    let allocation = allocate_env(&OsFiles, &root, "one", &aliases(), ENVS, &mut |from, to| {
        calls.push((from, to, state(&root)));
    })
    .expect("an index");

    assert_eq!(allocation, Allocation::Moved { from: 9, to: 1 });
    assert_eq!(calls, [(9, 1, before.to_owned())]);
    assert_eq!(state(&root), "[env_index]\none = 1 # moved\nzed = 7\n");
}

#[test]
fn a_state_file_that_cannot_be_parsed_is_refused_and_left_as_it_was() {
    for bytes in [&[0xff, 0xfe][..], &b"[env_index\n"[..]] {
        let tree = TempTree::new().expect("an isolated tree");
        let root = workspace(&tree, Some(""));
        std::fs::write(state_path(&root), bytes).expect("a state file");
        let before = snapshot(&root);

        let allocated = allocate(&root, "new");
        let released = release(&OsFiles, &root, "new");

        let refused = |error: &ConfigError| {
            matches!(
                error,
                ConfigError::FileRead { path, cause: FileCause::Io(_) | FileCause::Toml(_) }
                    if *path == state_path(&root)
            )
        };
        assert!(
            matches!(&allocated, Err(AllocateError::State(error)) if refused(error)),
            "{allocated:?}"
        );
        assert!(
            matches!(&released, Err(error) if refused(error)),
            "{released:?}"
        );
        assert_eq!(snapshot(&root), before);
    }
}

#[test]
fn a_refused_decision_leaves_the_file_as_it_was() {
    let tree = TempTree::new().expect("an isolated tree");
    // The buffer slot.
    let root = workspace(&tree, Some("[env_index]\nzed = 2\n"));
    let before = snapshot(&root);

    let allocated = allocate(&root, "zed");

    assert!(
        matches!(
            &allocated,
            Err(AllocateError::Index(EnvIndexError::RecordedReserved {
                index: 2,
                ..
            }))
        ),
        "{allocated:?}"
    );
    assert_eq!(snapshot(&root), before);
}

#[test]
fn releasing_the_last_entry_leaves_an_empty_table() {
    for old in [
        "[env_index]\nzed = 7\n",
        "env_index = { zed = 7 }\n",
        "env_index.zed = 7\n",
    ] {
        let tree = TempTree::new().expect("an isolated tree");
        let root = workspace(&tree, Some(old));

        let released = release(&OsFiles, &root, "zed").expect("a release");

        assert_eq!(released, Some(7), "{old}");
        assert_eq!(state(&root), "[env_index]\n", "{old}");
    }
}

#[test]
fn releasing_an_unrecorded_name_leaves_the_file_as_it_was() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = workspace(&tree, Some("env_index={zed=7,odd=\"x\"}\n"));
    let before = snapshot(&root);

    for name in ["abe", "odd"] {
        let released = release(&OsFiles, &root, name).expect("a release");

        assert_eq!(released, None, "{name}");
    }
    assert_eq!(snapshot(&root), before);
}

#[test]
fn names_allocated_at_once_are_all_recorded_at_indexes_of_their_own() {
    let tree = TempTree::new().expect("an isolated tree");
    let root = workspace(&tree, None);
    // With one alias and ten slots the band is 3..=10: one slot for each name, so a name whose hash slot
    // another has taken gets an index of its own only by probing past the record of the other.
    let envs = 10;
    let allocate = |name: &str| {
        allocate_env(&OsFiles, &root, name, &aliases(), envs, &mut |_, _| {}).expect("an index")
    };
    let wanted: Vec<String> = (0..8).map(|number| format!("env-{number}")).collect();
    let start = Barrier::new(wanted.len());

    thread::scope(|scope| {
        for name in &wanted {
            scope.spawn(|| {
                start.wait();
                allocate(name);
            });
        }
    });

    let recorded = entries(&root);
    assert_eq!(
        names(&root).into_iter().collect::<BTreeSet<_>>(),
        wanted.iter().cloned().collect::<BTreeSet<_>>()
    );
    let indexes: BTreeSet<i64> = recorded.iter().map(|&(_, index)| index).collect();
    assert_eq!(indexes, (3..=10).collect(), "{recorded:?}");
    // The next load accepts the file: every name is answered as recorded, at the index the file holds.
    for (name, index) in recorded {
        assert_eq!(allocate(&name), Allocation::Recorded { index });
    }
}
