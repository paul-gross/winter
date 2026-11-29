//! The variables of a scope: what a scope is, how its bands resolve, and how a command entry's value is looked
//! up.

use std::collections::BTreeMap;

use crate::config_model::{Ports, Workspace};
use crate::env_index;
use crate::termination::{ConfigError, EnvError};

pub(crate) mod lookup;
pub(crate) mod resolve;

/// The name of the scope that is the workspace itself, whatever the registry records for the name.
pub const WORKSPACE_SCOPE: &str = "workspace";

/// What variables are computed for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    Workspace,
    /// A feature environment the registry records, by its name.
    Feature(String),
}

/// A scope with what its managed variables are made of, before any band entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub scope: Scope,
    /// 0 for the workspace, else the recorded index, whether or not the layout places it in the band.
    pub index: i64,
    /// `None` for the workspace, and for a feature whose port base does not fit in 64 bits.
    pub port_base: Option<i64>,
    /// The port base of index 0.
    pub workspace_port_base: i64,
    pub service_prefix: String,
    pub index_fault: Option<IndexFault>,
}

/// A recorded index outside the index layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum IndexFault {
    /// 0, the workspace scope's.
    #[error("it is reserved for the workspace scope")]
    Reserved,
    /// The slot after the aliases, which is never assigned.
    #[error("it is the buffer slot, which is never assigned")]
    Buffer,
    /// Below 0, or above `envs_per_workspace`; or any index whose port base does not fit in 64 bits.
    #[error("it is outside the index layout")]
    OutsideLayout,
}

/// The identity of the scope named `scope`: [`WORKSPACE_SCOPE`], or a name `registry` records. Reads only its
/// arguments, so nothing is allocated, probed, or recorded.
///
/// Any other name is [`EnvError::UnknownScope`]: no index is derived from a name, so neither a directory of
/// that name nor an alias the registry does not yet record makes it known. A recorded index is answered as it
/// stands, with its [`IndexFault`] when it has one.
///
/// Precondition: `workspace` is loaded and `registry` is the one its state file holds.
pub fn identity(
    workspace: &Workspace,
    registry: &BTreeMap<String, i64>,
    scope: &str,
) -> Result<Identity, EnvError> {
    let ports = &workspace.config.ports;
    let (scope, index, port_base, index_fault) = if scope == WORKSPACE_SCOPE {
        (Scope::Workspace, 0, None, None)
    } else {
        let Some(&index) = registry.get(scope) else {
            return Err(EnvError::UnknownScope {
                scope: scope.to_owned(),
            });
        };
        let port_base = ports.port_base(index);
        // A port base that does not fit puts the index outside the layout, whatever slot it names.
        let fault = match port_base {
            Some(_) => index_fault(ports, index),
            None => Some(IndexFault::OutsideLayout),
        };
        (Scope::Feature(scope.to_owned()), index, port_base, fault)
    };
    Ok(Identity {
        scope,
        index,
        port_base,
        // The port base of index 0 is `base_port`.
        workspace_port_base: ports.base_port,
        service_prefix: workspace.config.service_prefix.clone(),
        index_fault,
    })
}

/// How the recorded `index` of a feature falls outside the index layout, if it does.
fn index_fault(ports: &Ports, index: i64) -> Option<IndexFault> {
    if index == 0 {
        Some(IndexFault::Reserved)
    } else if index == env_index::buffer_slot(&ports.env_aliases) {
        Some(IndexFault::Buffer)
    } else if !env_index::within_layout(index, ports.envs_per_workspace) {
        Some(IndexFault::OutsideLayout)
    } else {
        None
    }
}

/// The names of the managed variables, in their order.
pub const MANAGED_NAMES: [&str; 5] = [
    "WINTER_ENV",
    "WINTER_ENV_INDEX",
    "WINTER_PORT_BASE",
    "WINTER_WORKSPACE_PORT_BASE",
    "WINTER_SERVICE_PREFIX",
];

/// The managed variables of `identity`, in [`MANAGED_NAMES`] order. `WINTER_PORT_BASE` is left out when the
/// identity has no port base.
pub fn managed_variables(identity: &Identity) -> Vec<(String, String)> {
    let env = match &identity.scope {
        Scope::Workspace => WORKSPACE_SCOPE,
        Scope::Feature(name) => name,
    };
    // One value for each of `MANAGED_NAMES`, in its order.
    let values = [
        Some(env.to_owned()),
        Some(identity.index.to_string()),
        identity.port_base.map(|base| base.to_string()),
        Some(identity.workspace_port_base.to_string()),
        Some(identity.service_prefix.clone()),
    ];
    MANAGED_NAMES
        .into_iter()
        .zip(values)
        .filter_map(|(name, value)| Some((name.to_owned(), value?)))
        .collect()
}

/// The failure of the domain entry of `winter env`.
#[derive(Debug, thiserror::Error)]
pub enum EnvCommandError {
    #[error(transparent)]
    Config(Box<ConfigError>),
    #[error(transparent)]
    Env(Box<EnvError>),
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::config_load;
    use crate::files::{MemoryFiles, ReadFiles};
    use crate::state_registry;

    /// Two aliases, so index 3 is the buffer slot, and a layout that ends at 8.
    const CONFIG: &str = "service_prefix = \"acme\"\nbase_port = 5000\nports_per_env = 10\n\
        env_aliases = [\"alpha\", \"beta\"]\nenvs_per_workspace = 8\n";

    fn loaded(files: &MemoryFiles) -> (Workspace, BTreeMap<String, i64>) {
        let workspace = config_load::load(files, Path::new("/ws")).expect("a workspace");
        let registry = state_registry::read(files, &workspace.root).expect("a registry");
        (workspace, registry)
    }

    fn files(config: &str, state: &str) -> MemoryFiles {
        MemoryFiles::default()
            .with("/ws/.winter/config.toml", config.as_bytes())
            .with("/ws/.winter/state.toml", state.as_bytes())
    }

    fn identity_in(config: &str, state: &str, scope: &str) -> Result<Identity, EnvError> {
        let (workspace, registry) = loaded(&files(config, state));
        identity(&workspace, &registry, scope)
    }

    fn recorded(index: i64) -> Identity {
        let state = format!("[env_index]\nfeature-x = {index}\n");
        identity_in(CONFIG, &state, "feature-x").expect("an identity")
    }

    fn pairs(variables: &[(&str, &str)]) -> Vec<(String, String)> {
        variables
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn the_workspace_scope_is_index_0_with_no_port_base_of_its_own() {
        // A recorded entry of the reserved name does not change the answer.
        for state in ["", "[env_index]\nworkspace = 5\n"] {
            let answer = identity_in(CONFIG, state, WORKSPACE_SCOPE).expect("an identity");

            assert_eq!(
                answer,
                Identity {
                    scope: Scope::Workspace,
                    index: 0,
                    port_base: None,
                    workspace_port_base: 5000,
                    service_prefix: "acme".to_owned(),
                    index_fault: None,
                },
                "{state}"
            );
        }
    }

    #[test]
    fn a_recorded_name_answers_its_index_and_port_base_with_no_fault() {
        let answer = identity_in(CONFIG, "[env_index]\nalpha = 1\n", "alpha").expect("an identity");

        assert_eq!(
            answer,
            Identity {
                scope: Scope::Feature("alpha".to_owned()),
                index: 1,
                port_base: Some(5010),
                workspace_port_base: 5000,
                service_prefix: "acme".to_owned(),
                index_fault: None,
            }
        );
    }

    #[test]
    fn an_alias_recorded_off_its_position_answers_the_recorded_index() {
        // `beta` is the second alias.
        let answer = identity_in(CONFIG, "[env_index]\nbeta = 6\n", "beta").expect("an identity");

        assert_eq!(answer.index, 6);
        assert_eq!(answer.port_base, Some(5060));
        assert_eq!(answer.index_fault, None);
    }

    #[test]
    fn a_recorded_index_outside_the_layout_is_kept_with_its_fault() {
        let cases = [
            (0, Some(IndexFault::Reserved)),
            (2, None),
            (3, Some(IndexFault::Buffer)),
            (4, None),
            (8, None),
            (-1, Some(IndexFault::OutsideLayout)),
            (9, Some(IndexFault::OutsideLayout)),
        ];

        for (index, fault) in cases {
            let answer = recorded(index);

            assert_eq!(answer.index, index);
            assert_eq!(answer.port_base, Some(5000 + index * 10), "{index}");
            assert_eq!(answer.index_fault, fault, "{index}");
        }
    }

    #[test]
    fn a_port_base_that_does_not_fit_is_absent_and_outside_the_layout() {
        // The product overflows, and then the sum alone.
        let cases = [
            (CONFIG.to_owned(), i64::MAX),
            (format!("base_port = {}\n", i64::MAX), 1),
        ];

        for (config, index) in cases {
            let state = format!("[env_index]\nfeature-x = {index}\n");

            let answer = identity_in(&config, &state, "feature-x").expect("an identity");

            assert_eq!(answer.port_base, None, "{index}");
            assert_eq!(
                answer.index_fault,
                Some(IndexFault::OutsideLayout),
                "{index}"
            );
            assert_eq!(answer.scope, Scope::Feature("feature-x".to_owned()));
        }
    }

    #[test]
    fn an_unrecorded_name_is_unknown_whether_a_directory_or_an_alias() {
        let files = files(CONFIG, "[env_index]\nalpha = 1\n").dir("/ws/feature-x");
        let (workspace, registry) = loaded(&files);
        assert!(files.is_dir(Path::new("/ws/feature-x")));

        for name in ["feature-x", "beta"] {
            let error = identity(&workspace, &registry, name).expect_err("a refusal");

            assert!(
                matches!(&error, EnvError::UnknownScope { scope } if scope == name),
                "{error:?}"
            );
        }
    }

    #[test]
    fn a_feature_scope_has_the_five_managed_variables_in_order() {
        let variables = managed_variables(&recorded(4));

        assert_eq!(
            variables,
            pairs(&[
                ("WINTER_ENV", "feature-x"),
                ("WINTER_ENV_INDEX", "4"),
                ("WINTER_PORT_BASE", "5040"),
                ("WINTER_WORKSPACE_PORT_BASE", "5000"),
                ("WINTER_SERVICE_PREFIX", "acme"),
            ])
        );
        let names: Vec<&str> = variables.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, MANAGED_NAMES);
    }

    #[test]
    fn the_workspace_scope_has_no_port_base_variable() {
        let workspace = identity_in(CONFIG, "", WORKSPACE_SCOPE).expect("an identity");

        assert_eq!(
            managed_variables(&workspace),
            pairs(&[
                ("WINTER_ENV", "workspace"),
                ("WINTER_ENV_INDEX", "0"),
                ("WINTER_WORKSPACE_PORT_BASE", "5000"),
                ("WINTER_SERVICE_PREFIX", "acme"),
            ])
        );
    }

    #[test]
    fn a_feature_with_no_port_base_still_names_itself() {
        let variables = managed_variables(&recorded(i64::MAX));

        assert_eq!(
            variables,
            pairs(&[
                ("WINTER_ENV", "feature-x"),
                ("WINTER_ENV_INDEX", &i64::MAX.to_string()),
                ("WINTER_WORKSPACE_PORT_BASE", "5000"),
                ("WINTER_SERVICE_PREFIX", "acme"),
            ])
        );
    }
}
