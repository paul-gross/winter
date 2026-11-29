/// One child's portion of an environment's port band.
#[derive(Debug, PartialEq, Eq)]
pub struct Slice {
    pub size: i64,
    pub base: i64,
}

/// Split the band equally, reserving position zero for the parent.
pub fn slice(
    ports_per_env: i64,
    nested_count: usize,
    position: usize,
    env_port_base: i64,
) -> Slice {
    let size = ports_per_env.div_euclid((nested_count + 1) as i64);
    Slice {
        size,
        base: env_port_base + position as i64 * size,
    }
}

/// Values the parent delegates to a child, including the already composed prefix.
pub fn delegated(base: i64, prefix: &str, envs: Option<i64>) -> Vec<(&'static str, toml::Value)> {
    let mut values = vec![
        ("base_port", toml::Value::Integer(base)),
        ("service_prefix", toml::Value::String(prefix.to_owned())),
    ];
    if let Some(envs) = envs {
        values.push(("env_aliases", toml::Value::Array(vec![])));
        values.push(("envs_per_workspace", toml::Value::Integer(envs + 1)));
    }
    values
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
pub fn footprint(committed: &toml::Table, local_after: &toml::Table) -> i64 {
    let integer = |key: &str, default| {
        local_after
            .get(key)
            .and_then(toml::Value::as_integer)
            .or_else(|| committed.get(key).and_then(toml::Value::as_integer))
            .unwrap_or(default)
    };
    (integer("envs_per_workspace", 48) + 1) * integer("ports_per_env", 20)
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
            slice(20, 2, 1, 1000),
            Slice {
                size: 6,
                base: 1006
            }
        );
        assert_eq!(
            slice(20, 2, 2, 1000),
            Slice {
                size: 6,
                base: 1012
            }
        );
        assert_eq!(
            slice(2, 2, 2, 1000),
            Slice {
                size: 0,
                base: 1000
            }
        );
    }

    #[test]
    fn delegated_values_include_optional_capacity() {
        let basic = delegated(1006, "winter-dev-api", None);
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
        assert_eq!(delegated(1006, "winter-dev-api", Some(3)), with_envs);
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
            ),
            42
        );
        assert_eq!(
            footprint(
                &committed,
                &table("envs_per_workspace = true\nports_per_env = 'bad'")
            ),
            40
        );
        assert_eq!(
            footprint(
                &table("envs_per_workspace = false\nports_per_env = 1.5"),
                &table("envs_per_workspace = 'bad'\nports_per_env = true")
            ),
            980
        );
        assert_eq!(
            footprint(
                &committed,
                &table("envs_per_workspace = 2\nports_per_env = false")
            ),
            30
        );
    }
}
