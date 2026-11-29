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
    let integer = |key: &str, default| {
        local_after
            .get(key)
            .and_then(toml::Value::as_integer)
            .or_else(|| committed.get(key).and_then(toml::Value::as_integer))
            .unwrap_or(default)
    };
    let count = i128::from(integer("envs_per_workspace", 48)) + 1;
    let ports = i128::from(integer("ports_per_env", 20));
    i64::try_from(count * ports).map_err(|_| DelegationOverflow::Footprint)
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
