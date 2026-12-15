use std::ffi::OsStr;
use std::path::Path;

use crate::bootstrap::{Action, InitEvent, checkout};
use crate::config_edit::{sets_local_keys, upsert_local_keys};
use crate::config_file;
use crate::config_model::{Ports as PortLayout, ProjectRepository, Workspace};
use crate::env_index;
use crate::state_registry;
use crate::termination::{ConfigError, InternalError, RepoMessage};
use crate::workspace_files::{CONFIG_FILE, LOCAL_CONFIG_FILE};

use super::{Nesting, config_unreadable, refusal, unreadable};

/// The command of the child's reconciliation, as its events and its failure name it.
const CHILD_INIT: &str = "winter-workspace setup";
/// The outer local keys a child inherits when its entry names none.
const INHERITED_BY_DEFAULT: &str = "git";

/// One child's portion of an environment's port band.
#[derive(Debug, PartialEq, Eq)]
pub struct Slice {
    pub size: i64,
    pub base: i64,
}

/// An allocation value cannot be represented as a TOML integer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DelegationOverflow {
    #[error("nested slice base exceeds the integer range")]
    SliceBase,
    #[error("delegated environment count exceeds the integer range")]
    EnvironmentCount,
    #[error("nested footprint exceeds the integer range")]
    Footprint,
}

/// Split the band equally, reserving position zero for the parent.
pub fn slice(
    ports_per_env: i64,
    nested_count: usize,
    position: usize,
    env_port_base: i64,
) -> Result<Slice, DelegationOverflow> {
    let size = i128::from(ports_per_env).div_euclid(nested_count as i128 + 1);
    let base = (position as i128)
        .checked_mul(size)
        .and_then(|offset| offset.checked_add(i128::from(env_port_base)))
        .and_then(|base| i64::try_from(base).ok())
        .ok_or(DelegationOverflow::SliceBase)?;
    Ok(Slice {
        size: size as i64,
        base,
    })
}

/// Values the parent delegates to a child, including the already composed prefix.
pub fn delegated(
    base: i64,
    prefix: &str,
    envs: Option<i64>,
) -> Result<Vec<(&'static str, toml::Value)>, DelegationOverflow> {
    let mut values = vec![
        ("base_port", toml::Value::Integer(base)),
        ("service_prefix", toml::Value::String(prefix.to_owned())),
    ];
    if let Some(envs) = envs {
        values.push(("env_aliases", toml::Value::Array(vec![])));
        let count = envs
            .checked_add(1)
            .ok_or(DelegationOverflow::EnvironmentCount)?;
        values.push(("envs_per_workspace", toml::Value::Integer(count)));
    }
    Ok(values)
}

/// Copy selected keys from the outer local layer, excluding repository catalogs.
pub fn inherited(outer_local: &toml::Table, names: &[String]) -> Vec<(String, toml::Value)> {
    names
        .iter()
        .filter(|name| {
            !matches!(
                name.as_str(),
                "project_repository" | "standalone_repository"
            )
        })
        .filter_map(|name| {
            outer_local
                .get(name)
                .map(|value| (name.clone(), value.clone()))
        })
        .collect()
}

/// Compute the child's shared and feature-environment port footprint.
pub fn footprint(
    committed: &toml::Table,
    local_after: &toml::Table,
) -> Result<i64, DelegationOverflow> {
    let count = i128::from(layered(committed, local_after, "envs_per_workspace", 48)) + 1;
    let ports = i128::from(ports_per_env(committed, local_after));
    i64::try_from(count * ports).map_err(|_| DelegationOverflow::Footprint)
}

/// The child's `ports_per_env`, as [`footprint`] reads it.
fn ports_per_env(committed: &toml::Table, local_after: &toml::Table) -> i64 {
    layered(committed, local_after, "ports_per_env", 20)
}

/// The integer of `key` in the local layer, else in the committed one, else `default`.
fn layered(committed: &toml::Table, local_after: &toml::Table, key: &str, default: i64) -> i64 {
    local_after
        .get(key)
        .and_then(toml::Value::as_integer)
        .or_else(|| committed.get(key).and_then(toml::Value::as_integer))
        .unwrap_or(default)
}

/// The nested step of one env worktree: verifies the child workspace at `root`, writes the values the parent
/// delegates and the settings it passes down into the child's local configuration, and runs the child's bare
/// `winter-workspace setup`.
///
/// `project` declares `nested`, and the index of `env` is the one the state file of `workspace` records by now.
/// A refusal writes nothing and starts no `setup`. A slice that moves is reported before the write.
pub(crate) fn reconcile(
    nesting: &Nesting<'_>,
    workspace: &Workspace,
    project: &ProjectRepository,
    root: &Path,
    env: &str,
    sink: &mut dyn FnMut(InitEvent),
) -> Result<(), checkout::Cause> {
    let Some(nested) = &project.nested else {
        return Ok(());
    };
    nesting
        .ensure_verified(root)
        .map_err(checkout::Cause::Repo)?;

    let default_names = [INHERITED_BY_DEFAULT.to_owned()];
    let names = nested.inherit_local.as_deref().unwrap_or(&default_names);
    let outer_local = if names.is_empty() {
        toml::Table::new()
    } else {
        read_config(nesting, root, &workspace.root.join(LOCAL_CONFIG_FILE))?
    };
    let committed = read_config(nesting, root, &root.join(CONFIG_FILE))?;

    let repo = &project.common.name;
    let overflow = |cause: DelegationOverflow| overflow_refusal(root, repo, env, cause);
    let index = env_index_of(nesting, workspace, env)?;
    let ports = &workspace.config.ports;
    let projects = &workspace.config.project_repositories;
    let slice = env_slice(ports, projects, repo, index).map_err(overflow)?;
    let prefix = format!("{}-{env}-{repo}", workspace.config.service_prefix);
    let delegated = delegated(slice.base, &prefix, nested.envs).map_err(overflow)?;
    let inherited = inherited(&outer_local, names);
    let mut values = inherited.clone();
    for (key, value) in &delegated {
        match values.iter_mut().find(|(held, _)| held == key) {
            Some((_, held)) => *held = value.clone(),
            None => values.push(((*key).to_owned(), value.clone())),
        }
    }

    let overlay = root.join(LOCAL_CONFIG_FILE);
    // The edit cannot fail: what refuses the write is kept until the update returns.
    let mut refused = None;
    let updated = nesting.ports.writer.update(&overlay, &mut |current| {
        let edit = Overlay {
            root,
            path: &overlay,
            repo,
            env,
            workspace,
            slice: &slice,
            committed: &committed,
            values: &values,
        };
        match edit.apply(current.unwrap_or_default(), sink) {
            Ok(replacement) => replacement,
            Err(cause) => {
                refused = Some(cause);
                None
            }
        }
    });
    if let Some(cause) = refused {
        return Err(cause);
    }
    let replaced = updated.map_err(|cause| {
        checkout::Cause::Config(Box::new(ConfigError::FileWrite {
            path: overlay.clone(),
            cause,
        }))
    })?;
    if replaced {
        sink(action(
            repo,
            root,
            Action::NestedOverlayWritten,
            written_detail(&delegated, &inherited),
        ));
    }
    child_init(nesting, repo, root, sink)
}

/// The index of `env`: the one the state file records, else the one its name gives.
fn env_index_of(
    nesting: &Nesting<'_>,
    workspace: &Workspace,
    env: &str,
) -> Result<i64, checkout::Cause> {
    let ports = &workspace.config.ports;
    let registry = state_registry::read(nesting.ports.files, &workspace.root)
        .map_err(|error| checkout::Cause::Config(Box::new(error)))?;
    let slots = env_index::saturating_u32(ports.envs_per_workspace);
    Ok(env_index::lookup(env, &ports.env_aliases, slots, &registry).index)
}

/// The slice of the band of the env at `index` that belongs to the nested project `repo`.
fn env_slice(
    ports: &PortLayout,
    projects: &[ProjectRepository],
    repo: &str,
    index: i64,
) -> Result<Slice, DelegationOverflow> {
    // The product of two 64-bit values, and a third added, always fits 128 bits.
    let base = i128::from(ports.base_port) + i128::from(index) * i128::from(ports.ports_per_env);
    let base = i64::try_from(base).map_err(|_| DelegationOverflow::SliceBase)?;
    let nested = nested_names(projects);
    // Slice 0 is the parent's own.
    let position = 1 + nested.iter().take_while(|name| **name != repo).count();
    slice(ports.ports_per_env, nested.len(), position, base)
}

/// The names of the projects that declare `nested`, in configuration order.
fn nested_names(projects: &[ProjectRepository]) -> Vec<&str> {
    projects
        .iter()
        .filter(|project| project.nested.is_some())
        .map(|project| project.common.name.as_str())
        .collect()
}

/// A configuration file the step reads; an absent one holds no key.
fn read_config(
    nesting: &Nesting<'_>,
    root: &Path,
    path: &Path,
) -> Result<toml::Table, checkout::Cause> {
    config_file::read(nesting.ports.files, path)
        .map_err(|error| checkout::Cause::Repo(config_unreadable(root, path, &error)))
}

/// What the locked update of a child's local configuration is made from.
struct Overlay<'a> {
    root: &'a Path,
    path: &'a Path,
    repo: &'a str,
    env: &'a str,
    workspace: &'a Workspace,
    slice: &'a Slice,
    committed: &'a toml::Table,
    values: &'a [(String, toml::Value)],
}

impl Overlay<'_> {
    /// The bytes that replace `current`, or `None` when it holds every value already. A footprint above the
    /// slice is refused, and a moved `base_port` is reported once nothing can refuse the write any more.
    fn apply(
        &self,
        current: &[u8],
        sink: &mut dyn FnMut(InitEvent),
    ) -> Result<Option<Vec<u8>>, checkout::Cause> {
        let not_loaded = |error: ConfigError| {
            checkout::Cause::Repo(config_unreadable(self.root, self.path, &error))
        };
        let held = config_file::parse(self.path, current).map_err(not_loaded)?;
        // Bytes that parsed are UTF-8.
        let text = std::str::from_utf8(current).map_err(|error| {
            checkout::Cause::Internal(Box::new(InternalError::unexpected(error)))
        })?;
        self.check_fit(&held)?;

        let edited = upsert_local_keys(text, self.values).map_err(|error| {
            checkout::Cause::Repo(unreadable(self.root, self.path, error.to_string()))
        })?;
        if let Some(edited) = &edited
            && !sets_local_keys(text, edited, self.values)
        {
            let fault = format!(
                "the edit of {} does not hold what was to be written",
                self.path.display()
            );
            return Err(checkout::Cause::Internal(Box::new(
                InternalError::unexpected(fault),
            )));
        }
        if let Some(old) = held.get("base_port").and_then(toml::Value::as_integer)
            && old != self.slice.base
        {
            sink(action(
                self.repo,
                self.root,
                Action::NestedAllocationMoved,
                format!("base_port {old} -> {}", self.slice.base),
            ));
        }
        Ok(edited.map(String::into_bytes))
    }

    /// Refuses a child that, with the values laid over what it holds, needs more ports than its slice has.
    fn check_fit(&self, held: &toml::Table) -> Result<(), checkout::Cause> {
        let overflow = |cause| overflow_refusal(self.root, self.repo, self.env, cause);
        let mut local_after = held.clone();
        for (key, value) in self.values {
            local_after.insert(key.clone(), value.clone());
        }
        let used = footprint(self.committed, &local_after).map_err(overflow)?;
        let available = self.slice.size;
        if used <= available {
            return Ok(());
        }
        let nested = nested_names(&self.workspace.config.project_repositories).len();
        // A count of configuration entries is far below the largest integer.
        let slices = i64::try_from(nested).unwrap_or(i64::MAX - 1) + 1;
        let raise_to = used
            .checked_mul(slices)
            .ok_or_else(|| overflow(DelegationOverflow::Footprint))?;
        let per_env = ports_per_env(self.committed, &local_after);
        Err(checkout::Cause::Repo(refusal(
            self.root,
            RepoMessage::DelegationRefused {
                repo: self.repo.to_owned(),
                env: self.env.to_owned(),
                used,
                available,
                per_env,
                outer_ports_per_env: self.workspace.config.ports.ports_per_env,
                slices,
                raise_to,
                envs_fit: envs_fit(available, per_env),
            },
        )))
    }
}

/// The largest `envs` setting whose footprint fits a slice of `size`, when there is one of at least 1.
fn envs_fit(size: i64, per_env: i64) -> Option<i64> {
    if per_env <= 0 {
        return None;
    }
    // A positive divisor makes the Euclidean quotient the floored one.
    let envs = size.div_euclid(per_env).checked_sub(2)?;
    (envs >= 1).then_some(envs)
}

fn overflow_refusal(
    root: &Path,
    repo: &str,
    env: &str,
    cause: DelegationOverflow,
) -> checkout::Cause {
    checkout::Cause::Repo(refusal(
        root,
        RepoMessage::DelegationOverflow {
            repo: repo.to_owned(),
            env: env.to_owned(),
            cause: cause.to_string(),
        },
    ))
}

/// Each delegated key with its value as TOML writes it on a line, then the names of what was inherited.
fn written_detail(
    delegated: &[(&str, toml::Value)],
    inherited: &[(String, toml::Value)],
) -> String {
    let values: Vec<String> = delegated
        .iter()
        .map(|(key, value)| format!("{key} = {value}"))
        .collect();
    let mut detail = values.join(", ");
    if !inherited.is_empty() {
        let names: Vec<&str> = inherited.iter().map(|(name, _)| name.as_str()).collect();
        detail.push_str("; inherited ");
        detail.push_str(&names.join(", "));
    }
    detail
}

/// Runs the child's bare `winter-workspace setup`, handing each of its lines to `sink`.
fn child_init(
    nesting: &Nesting<'_>,
    repo: &str,
    root: &Path,
    sink: &mut dyn FnMut(InitEvent),
) -> Result<(), checkout::Cause> {
    sink(InitEvent::CmdStarted {
        repo: repo.to_owned(),
        command: CHILD_INIT.to_owned(),
    });
    let args = ["setup"].map(OsStr::new);
    let returncode = nesting
        .run(root, &args, &mut |line| {
            sink(InitEvent::CmdOutputLine {
                repo: repo.to_owned(),
                line: line.to_owned(),
            });
        })
        .map_err(checkout::Cause::Repo)?;
    sink(InitEvent::CmdCompleted {
        repo: repo.to_owned(),
        command: CHILD_INIT.to_owned(),
        returncode,
    });
    if returncode == 0 {
        return Ok(());
    }
    Err(checkout::Cause::Repo(refusal(
        root,
        RepoMessage::NestedCommandFailed {
            command: CHILD_INIT.to_owned(),
            returncode,
        },
    )))
}

fn action(repo: &str, root: &Path, action: Action, detail: String) -> InitEvent {
    InitEvent::RepoAction {
        repo: repo.to_owned(),
        location: root.display().to_string(),
        action,
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> toml::Table {
        text.parse().unwrap()
    }

    #[test]
    fn slices_reserve_parent_and_discard_remainder() {
        assert_eq!(
            slice(20, 2, 1, 1000).unwrap(),
            Slice {
                size: 6,
                base: 1006
            }
        );
        assert_eq!(
            slice(20, 2, 2, 1000).unwrap(),
            Slice {
                size: 6,
                base: 1012
            }
        );
        assert_eq!(
            slice(2, 2, 2, 1000).unwrap(),
            Slice {
                size: 0,
                base: 1000
            }
        );
        assert_eq!(
            slice(20, 3, 2, 1000).unwrap(),
            Slice {
                size: 5,
                base: 1010
            }
        );
    }

    #[test]
    fn delegated_values_include_optional_capacity() {
        let basic = delegated(1006, "winter-dev-api", None).unwrap();
        assert_eq!(
            basic,
            vec![
                ("base_port", toml::Value::Integer(1006)),
                (
                    "service_prefix",
                    toml::Value::String("winter-dev-api".into())
                ),
            ]
        );
        let mut with_envs = basic;
        with_envs.push(("env_aliases", toml::Value::Array(vec![])));
        with_envs.push(("envs_per_workspace", toml::Value::Integer(4)));
        assert_eq!(
            delegated(1006, "winter-dev-api", Some(3)).unwrap(),
            with_envs
        );
    }

    #[test]
    fn inherited_copies_selected_local_values_whole_except_catalogs() {
        let outer = table(
            r#"
            git = { name = "Alice", extra = { enabled = true } }
            project_repository = [{ name = "api" }]
            standalone_repository = [{ name = "tools" }]
            other = 42
        "#,
        );
        assert_eq!(
            inherited(&outer, &["git".into()]),
            vec![("git".into(), outer["git"].clone())]
        );
        assert!(inherited(&outer, &[]).is_empty());
        assert!(
            inherited(
                &outer,
                &[
                    "missing".into(),
                    "project_repository".into(),
                    "standalone_repository".into()
                ]
            )
            .is_empty()
        );
        assert_eq!(
            inherited(&outer, &["other".into(), "git".into()]),
            vec![
                ("other".into(), outer["other"].clone()),
                ("git".into(), outer["git"].clone())
            ]
        );
    }

    #[test]
    fn footprint_selects_integer_layers_independently() {
        let committed = table("envs_per_workspace = 3\nports_per_env = 10");
        assert_eq!(
            footprint(
                &committed,
                &table("envs_per_workspace = 5\nports_per_env = 7")
            )
            .unwrap(),
            42
        );
        assert_eq!(
            footprint(
                &committed,
                &table("envs_per_workspace = true\nports_per_env = 'bad'")
            )
            .unwrap(),
            40
        );
        assert_eq!(
            footprint(
                &table("envs_per_workspace = false\nports_per_env = 1.5"),
                &table("envs_per_workspace = 'bad'\nports_per_env = true")
            )
            .unwrap(),
            980
        );
        assert_eq!(
            footprint(
                &committed,
                &table("envs_per_workspace = 2\nports_per_env = false")
            )
            .unwrap(),
            30
        );
    }

    #[test]
    fn overflow_is_reported_and_representable_boundaries_are_exact() {
        assert_eq!(slice(i64::MAX, 1, 1, 0).unwrap().base, i64::MAX / 2);
        assert_eq!(
            slice(20, 1, 1, i64::MAX),
            Err(DelegationOverflow::SliceBase)
        );
        assert_eq!(
            slice(-20, 1, 1, i64::MIN),
            Err(DelegationOverflow::SliceBase)
        );
        assert_eq!(slice(20, usize::MAX, 1, 0).unwrap().size, 0);
        assert_eq!(
            delegated(0, "x", Some(i64::MAX - 1)).unwrap()[3].1,
            toml::Value::Integer(i64::MAX)
        );
        assert_eq!(
            delegated(0, "x", Some(i64::MAX)),
            Err(DelegationOverflow::EnvironmentCount)
        );
        let empty = toml::Table::new();
        assert_eq!(
            footprint(
                &table("envs_per_workspace = 0\nports_per_env = 9223372036854775807"),
                &empty
            ),
            Ok(i64::MAX)
        );
        assert_eq!(
            footprint(
                &table("envs_per_workspace = 9223372036854775807\nports_per_env = 20"),
                &empty
            ),
            Err(DelegationOverflow::Footprint)
        );
        assert_eq!(
            footprint(
                &table("envs_per_workspace = 1\nports_per_env = -9223372036854775808"),
                &empty
            ),
            Err(DelegationOverflow::Footprint)
        );
        assert_eq!(
            footprint(
                &table("envs_per_workspace = 9223372036854775807\nports_per_env = 0"),
                &empty
            ),
            Ok(0)
        );
    }
}
