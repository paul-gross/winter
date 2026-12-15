//! The registry and the env directories one doctor run reads once and hands to the steps that need them.

use std::collections::BTreeMap;
use std::path::Path;

use crate::checks::{CheckStatus, ProbeResult};
use crate::config_model::Workspace;
use crate::files::ReadFiles;
use crate::termination::ConfigError;

/// The source of the port rows.
const PORT_SOURCE: &str = "port";
/// The source of the env band rows.
const ENV_BANDS_SOURCE: &str = "env-vars";

/// The remediation of every recorded index that is not valid.
const INDEX_REMEDIATION: &str = "Run `winter-workspace env destroy <name>` and re-init to get a valid index, or increase envs_per_workspace in .winter/config.toml.";

/// The answer of `state_registry::read_in_order`, kept whole: an unreadable registry stays an `Err` for the
/// steps that report it, never an empty one.
pub(super) type Registry = Result<Vec<(String, i64)>, ConfigError>;

/// The names of the envs under `root`, sorted: each directory entry that holds a child directory whose `.git`
/// is a file, as a worktree's is. A checkout's `.git` directory does not count, so `projects/` and
/// `.winter/ext/` are no envs. An entry whose child listing fails is no env and gives no message; a `root` that
/// cannot be listed is the `Err`.
pub(super) fn env_dirs(files: &dyn ReadFiles, root: &Path) -> std::io::Result<Vec<String>> {
    let mut envs: Vec<String> = files
        .entries(root)?
        .into_iter()
        .filter(|name| files.is_dir(&root.join(name)) && holds_worktree(files, &root.join(name)))
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    envs.sort();
    Ok(envs)
}

fn row(
    source: &str,
    name: &str,
    status: CheckStatus,
    message: String,
    remediation: Option<String>,
) -> ProbeResult {
    ProbeResult {
        source: source.to_owned(),
        name: name.to_owned(),
        status,
        message,
        remediation,
    }
}

/// The text that stands for a failed read of the env directories or the registry, when either failed.
fn unreadable(
    workspace: &Workspace,
    registry: &Registry,
    dirs: &std::io::Result<Vec<String>>,
) -> Option<String> {
    if let Err(error) = registry {
        return Some(error.to_string());
    }
    if let Err(error) = dirs {
        return Some(format!("cannot list {}: {error}", workspace.root.display()));
    }
    None
}

/// The port rows: the invariant of the port layout, then the drift of the registry from the env directories.
/// Reads nothing itself beyond what it is handed, except that it asks `files` whether a recorded env has its
/// directory.
pub(super) fn port(
    files: &dyn ReadFiles,
    workspace: &Workspace,
    registry: &Registry,
    dirs: &std::io::Result<Vec<String>>,
) -> Vec<ProbeResult> {
    let ports = &workspace.config.ports;
    let aliases = i64::try_from(ports.env_aliases.len()).unwrap_or(i64::MAX);
    let per_workspace = ports.envs_per_workspace;
    let mut rows = vec![row(
        PORT_SOURCE,
        "port config invariant",
        CheckStatus::Pass,
        format!(
            "envs_per_workspace={per_workspace} >= len(env_aliases)+2={}",
            aliases.saturating_add(2)
        ),
        None,
    )];
    if let Some(message) = unreadable(workspace, registry, dirs) {
        rows.push(row(
            PORT_SOURCE,
            "registry drift",
            CheckStatus::Fail,
            message,
            None,
        ));
        return rows;
    }
    let (Ok(registry), Ok(dirs)) = (registry, dirs) else {
        return rows;
    };

    let warn = |name: &str, message: String, remediation: String| {
        row(
            PORT_SOURCE,
            &format!("registry: {name}"),
            CheckStatus::Warn,
            message,
            Some(remediation),
        )
    };
    let valid = |index: i64| {
        (1..=aliases).contains(&index)
            || (aliases.saturating_add(2)..=per_workspace).contains(&index)
    };
    let mut hits = Vec::new();

    for (name, index) in registry {
        if !files.is_dir(&workspace.root.join(name)) {
            hits.push(warn(
                name,
                format!(
                    "registry entry (index={index}) has no env directory ({}) — stale entry",
                    workspace.root.join(name).display()
                ),
                format!(
                    "Run `winter-workspace env destroy {name}` to remove the stale registry entry, or re-run `winter-workspace env create {name}` to recreate the env."
                ),
            ));
        }
    }
    for name in dirs {
        if !registry.iter().any(|(recorded, _)| recorded == name) {
            hits.push(warn(
                name,
                "env directory exists but has no registry entry — created before the registry or manually"
                    .to_owned(),
                format!("Run `winter-workspace env create {name}` to record it in the registry."),
            ));
        }
    }
    for (name, index) in registry {
        let index = *index;
        if valid(index) {
            continue;
        }
        let message = if index == 0 {
            "recorded index 0 is reserved (index 0 must never be assigned)".to_owned()
        } else if index == aliases.saturating_add(1) {
            format!(
                "recorded index {index} is the buffer slot (N+1={index}) — never assigned by the allocator"
            )
        } else {
            format!(
                "recorded index {index} is outside the valid range (alias slots 1..{aliases}, hash band {}..{per_workspace})",
                aliases.saturating_add(2)
            )
        };
        hits.push(warn(
            name,
            message,
            INDEX_REMEDIATION.replace("<name>", name),
        ));
    }
    let mut by_name: Vec<&(String, i64)> = registry.iter().collect();
    by_name.sort_by(|a, b| a.0.cmp(&b.0));
    let mut holders: BTreeMap<i64, &str> = BTreeMap::new();
    for (name, index) in by_name {
        if let Some(first) = holders.get(index) {
            hits.push(warn(
                name,
                format!(
                    "index {index} is shared with env '{first}' — duplicate assignment detected"
                ),
                format!(
                    "Run `winter-workspace env destroy {name}` and re-init to get a unique index."
                ),
            ));
        } else {
            holders.insert(*index, name);
        }
    }

    if hits.is_empty() {
        hits.push(row(
            PORT_SOURCE,
            "registry drift",
            CheckStatus::Pass,
            format!(
                "{} registered, {} on disk — consistent",
                registry.len(),
                dirs.len()
            ),
            None,
        ));
    }
    rows.extend(hits);
    rows
}

/// The env band rows: one warning for each named band that is neither an env directory nor a recorded name.
pub(super) fn env_bands(
    workspace: &Workspace,
    registry: &Registry,
    dirs: &std::io::Result<Vec<String>>,
) -> Vec<ProbeResult> {
    let named = &workspace.config.env.named;
    if named.is_empty() {
        return Vec::new();
    }
    if let Some(message) = unreadable(workspace, registry, dirs) {
        return vec![row(
            ENV_BANDS_SOURCE,
            "env bands",
            CheckStatus::Fail,
            message,
            None,
        )];
    }
    let (Ok(registry), Ok(dirs)) = (registry, dirs) else {
        return Vec::new();
    };
    let mut names: Vec<&str> = named.iter().map(|(name, _)| name.as_str()).collect();
    names.sort_unstable();
    names
        .into_iter()
        .filter(|name| {
            !dirs.iter().any(|dir| dir == name)
                && !registry.iter().any(|(recorded, _)| recorded == name)
        })
        .map(|name| {
            row(
                ENV_BANDS_SOURCE,
                &format!("env band: {name}"),
                CheckStatus::Warn,
                format!("[env.{name}.vars] names an env that does not exist — never rendered for any scope"),
                Some(format!(
                    "If `{name}` is a typo for an existing env, fix the table name in .winter/config.toml. If it is intentionally kept for an env you plan to re-init later, no action is needed — the band stays dormant until an env named `{name}` exists again."
                )),
            )
        })
        .collect()
}

fn holds_worktree(files: &dyn ReadFiles, entry: &Path) -> bool {
    let Ok(children) = files.entries(entry) else {
        return false;
    };
    children.iter().any(|child| {
        let child = entry.join(child);
        files.is_dir(&child) && files.is_file(&child.join(".git"))
    })
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::Path;

    use super::{env_bands, env_dirs, port};
    use crate::checks::{CheckStatus, ProbeResult};
    use crate::config_load;
    use crate::config_model::Workspace;
    use crate::files::MemoryFiles;
    use crate::state_registry;

    fn dirs(files: &MemoryFiles) -> io::Result<Vec<String>> {
        env_dirs(files, Path::new("/ws"))
    }

    #[test]
    fn a_root_entry_holding_a_child_with_a_git_file_is_an_env() {
        let files = MemoryFiles::default().with("/ws/alpha/api/.git", b"gitdir: x");

        assert_eq!(dirs(&files).unwrap(), ["alpha"]);
    }

    #[test]
    fn a_git_directory_does_not_make_an_env() {
        let files = MemoryFiles::default()
            .with("/ws/projects/api/.git/HEAD", b"ref")
            .with("/ws/alpha/api/.git", b"gitdir: x");

        assert_eq!(dirs(&files).unwrap(), ["alpha"]);
    }

    #[test]
    fn an_entry_whose_child_listing_fails_is_left_out() {
        let files = MemoryFiles::default()
            .failing_dir("/ws/broken", io::ErrorKind::PermissionDenied)
            .with("/ws/alpha/api/.git", b"gitdir: x");

        assert_eq!(dirs(&files).unwrap(), ["alpha"]);
    }

    #[test]
    fn the_names_come_sorted() {
        let files = MemoryFiles::default()
            .with("/ws/zulu/api/.git", b"x")
            .with("/ws/alpha/api/.git", b"x")
            .with("/ws/mike/api/.git", b"x");

        assert_eq!(dirs(&files).unwrap(), ["alpha", "mike", "zulu"]);
    }

    #[test]
    fn a_root_that_cannot_be_listed_is_an_error() {
        let files = MemoryFiles::default().failing_dir("/ws", io::ErrorKind::PermissionDenied);

        assert_eq!(
            dirs(&files).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    const PORTS: &str = "env_aliases = [\"one\", \"two\"]\nenvs_per_workspace = 10\n";

    fn loaded(files: &MemoryFiles) -> Workspace {
        config_load::load(files, Path::new("/ws")).expect("a workspace")
    }

    /// The port rows of `files`, its state file read as the run reads it.
    fn port_rows(files: &MemoryFiles) -> Vec<ProbeResult> {
        let workspace = loaded(files);
        let registry = state_registry::read_in_order(files, &workspace.root);
        port(
            files,
            &workspace,
            &registry,
            &env_dirs(files, &workspace.root),
        )
    }

    fn band_rows(files: &MemoryFiles) -> Vec<ProbeResult> {
        let workspace = loaded(files);
        let registry = state_registry::read_in_order(files, &workspace.root);
        env_bands(&workspace, &registry, &env_dirs(files, &workspace.root))
    }

    fn base() -> MemoryFiles {
        MemoryFiles::default().with("/ws/.winter/config.toml", PORTS.as_bytes())
    }

    fn state(files: MemoryFiles, entries: &str) -> MemoryFiles {
        files.with(
            "/ws/.winter/state.toml",
            format!("[env_index]\n{entries}").as_bytes(),
        )
    }

    fn named(rows: &[ProbeResult]) -> Vec<(&str, CheckStatus)> {
        rows.iter().map(|r| (r.name.as_str(), r.status)).collect()
    }

    #[test]
    fn the_first_port_row_is_the_invariant_pass() {
        let rows = port_rows(&base());

        assert_eq!(rows[0].source, "port");
        assert_eq!(rows[0].name, "port config invariant");
        assert_eq!(rows[0].status, CheckStatus::Pass);
        assert_eq!(
            rows[0].message,
            "envs_per_workspace=10 >= len(env_aliases)+2=4"
        );
    }

    #[test]
    fn a_consistent_registry_passes_with_its_counts() {
        let files = state(base(), "alpha = 1\n").with("/ws/alpha/api/.git", b"x");

        let rows = port_rows(&files);

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].name, "registry drift");
        assert_eq!(rows[1].status, CheckStatus::Pass);
        assert_eq!(rows[1].message, "1 registered, 1 on disk — consistent");
    }

    #[test]
    fn a_recorded_env_without_a_directory_is_a_stale_entry() {
        let rows = port_rows(&state(base(), "ghost = 4\n"));

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].name, "registry: ghost");
        assert_eq!(rows[1].status, CheckStatus::Warn);
        assert_eq!(
            rows[1].message,
            "registry entry (index=4) has no env directory (/ws/ghost) — stale entry"
        );
        assert_eq!(
            rows[1].remediation.as_deref(),
            Some(
                "Run `winter-workspace env destroy ghost` to remove the stale registry entry, or re-run `winter-workspace env create ghost` to recreate the env."
            )
        );
    }

    #[test]
    fn an_env_directory_that_is_not_recorded_has_no_registry_entry() {
        let rows = port_rows(&base().with("/ws/alpha/api/.git", b"x"));

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].name, "registry: alpha");
        assert_eq!(
            rows[1].message,
            "env directory exists but has no registry entry — created before the registry or manually"
        );
        assert_eq!(
            rows[1].remediation.as_deref(),
            Some("Run `winter-workspace env create alpha` to record it in the registry.")
        );
    }

    #[test]
    fn indexes_off_the_valid_range_each_warn_by_kind() {
        let files = state(base(), "a0 = 0\nb3 = 3\nc11 = 11\nd = -1\n");

        let rows = port_rows(&files);

        let messages: Vec<&str> = rows
            .iter()
            .filter(|r| r.message.starts_with("recorded index"))
            .map(|r| r.message.as_str())
            .collect();
        assert_eq!(
            messages,
            [
                "recorded index 0 is reserved (index 0 must never be assigned)",
                "recorded index 3 is the buffer slot (N+1=3) — never assigned by the allocator",
                "recorded index 11 is outside the valid range (alias slots 1..2, hash band 4..10)",
                "recorded index -1 is outside the valid range (alias slots 1..2, hash band 4..10)",
            ]
        );
        let reserved = rows
            .iter()
            .find(|r| r.name == "registry: a0" && r.message.contains("reserved"))
            .unwrap();
        assert!(
            reserved.remediation.as_deref().unwrap().starts_with(
                "Run `winter-workspace env destroy a0` and re-init to get a valid index"
            )
        );
    }

    #[test]
    fn two_names_on_one_index_warn_on_the_later_name_naming_the_earlier() {
        let files = state(base(), "zed = 5\nabe = 5\n")
            .with("/ws/zed/api/.git", b"x")
            .with("/ws/abe/api/.git", b"x");

        let rows = port_rows(&files);

        assert_eq!(named(&rows[1..]), [("registry: zed", CheckStatus::Warn)]);
        assert_eq!(
            rows[1].message,
            "index 5 is shared with env 'abe' — duplicate assignment detected"
        );
        assert_eq!(
            rows[1].remediation.as_deref(),
            Some("Run `winter-workspace env destroy zed` and re-init to get a unique index.")
        );
    }

    #[test]
    fn a_name_hit_by_two_passes_has_two_rows() {
        let rows = port_rows(&state(base(), "ghost = 0\n"));

        assert_eq!(
            named(&rows[1..]),
            [
                ("registry: ghost", CheckStatus::Warn),
                ("registry: ghost", CheckStatus::Warn)
            ]
        );
        assert!(rows[1].message.contains("stale entry"));
        assert!(rows[2].message.contains("is reserved"));
    }

    #[test]
    fn a_true_index_reads_as_one() {
        let files = state(base(), "alpha = true\n").with("/ws/alpha/api/.git", b"x");

        assert_eq!(port_rows(&files)[1].status, CheckStatus::Pass);
    }

    #[test]
    fn an_unparsable_state_file_is_one_registry_drift_fail_with_the_error() {
        let files = base()
            .with("/ws/.winter/state.toml", b"not [valid")
            .with("/ws/alpha/api/.git", b"x");
        let workspace = loaded(&files);
        let registry = state_registry::read_in_order(&files, &workspace.root);

        let rows = port(
            &files,
            &workspace,
            &registry,
            &env_dirs(&files, &workspace.root),
        );

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].name, "registry drift");
        assert_eq!(rows[1].status, CheckStatus::Fail);
        assert_eq!(rows[1].message, registry.unwrap_err().to_string());
        assert_eq!(rows[1].remediation, None);
    }

    #[test]
    fn a_root_that_cannot_be_listed_is_one_registry_drift_fail() {
        let files = base();
        let workspace = loaded(&files);
        let registry = state_registry::read_in_order(&files, &workspace.root);
        let dirs = Err(io::Error::from(io::ErrorKind::PermissionDenied));

        let rows = port(&files, &workspace, &registry, &dirs);

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].status, CheckStatus::Fail);
        assert_eq!(
            rows[1].message,
            format!(
                "cannot list /ws: {}",
                io::Error::from(io::ErrorKind::PermissionDenied)
            )
        );
    }

    const BAND: &str = "[env.stale.vars]\nA = \"1\"\n";

    fn banded(extra: &str) -> MemoryFiles {
        MemoryFiles::default().with(
            "/ws/.winter/config.toml",
            format!("{PORTS}{extra}").as_bytes(),
        )
    }

    #[test]
    fn no_declared_band_gives_no_row() {
        assert!(band_rows(&base().with("/ws/alpha/api/.git", b"x")).is_empty());
    }

    #[test]
    fn a_band_naming_a_directory_or_a_recorded_env_gives_no_row() {
        let files = state(
            banded("[env.alpha.vars]\nA = \"1\"\n[env.beta.vars]\nA = \"1\"\n"),
            "beta = 4\n",
        )
        .with("/ws/alpha/api/.git", b"x");

        assert!(band_rows(&files).is_empty());
    }

    #[test]
    fn a_band_naming_no_env_warns_in_code_point_order() {
        let files = banded(&format!("{BAND}[env.abc.vars]\nA = \"1\"\n"));

        let rows = band_rows(&files);

        assert_eq!(
            named(&rows),
            [
                ("env band: abc", CheckStatus::Warn),
                ("env band: stale", CheckStatus::Warn)
            ]
        );
        assert_eq!(rows[1].source, "env-vars");
        assert_eq!(
            rows[1].message,
            "[env.stale.vars] names an env that does not exist — never rendered for any scope"
        );
        assert_eq!(
            rows[1].remediation.as_deref(),
            Some(
                "If `stale` is a typo for an existing env, fix the table name in .winter/config.toml. If it is intentionally kept for an env you plan to re-init later, no action is needed — the band stays dormant until an env named `stale` exists again."
            )
        );
    }

    #[test]
    fn a_band_named_as_an_alias_with_no_directory_and_no_record_still_warns() {
        let rows = band_rows(&banded("[env.one.vars]\nA = \"1\"\n"));

        assert_eq!(named(&rows), [("env band: one", CheckStatus::Warn)]);
    }

    #[test]
    fn a_registry_or_listing_failure_is_one_env_bands_fail_and_no_band_row() {
        let files = banded(BAND).with("/ws/.winter/state.toml", b"not [valid");
        let workspace = loaded(&files);
        let registry = state_registry::read_in_order(&files, &workspace.root);
        let message = registry.as_ref().unwrap_err().to_string();

        let rows = env_bands(&workspace, &registry, &env_dirs(&files, &workspace.root));

        assert_eq!(named(&rows), [("env bands", CheckStatus::Fail)]);
        assert_eq!(rows[0].message, message);

        let files = banded(BAND);
        let workspace = loaded(&files);
        let registry = state_registry::read_in_order(&files, &workspace.root);
        let dirs = Err(io::Error::from(io::ErrorKind::PermissionDenied));
        let rows = env_bands(&workspace, &registry, &dirs);
        assert_eq!(named(&rows), [("env bands", CheckStatus::Fail)]);
        assert!(rows[0].message.starts_with("cannot list /ws: "));
    }
}
