//! Ordered native fields and permission-loss reporting for each agent harness.

use super::canonical::{CanonicalAgent, Tools};
use super::resolve::{AgentResolution, ResolutionError, resolve};
use super::tiers::TierTable;
use super::yaml::{YamlMapping, YamlValue};
use crate::config_model::{DeclaredOverride, Vendor};

/// An agent's ordered native fields and, for Claude and OpenCode, its prompt body.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeAgent {
    pub vendor: Vendor,
    pub file_stem: String,
    pub fields: Vec<(YamlValue, YamlValue)>,
    pub body: Option<String>,
}

/// A canonical tool restriction dropped for a harness without a native replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionLoss {
    pub agent: String,
    pub vendor: Vendor,
}

/// A resolution failure or a Codex field that cannot be represented in TOML.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Resolution(#[from] ResolutionError),
    #[error("agent {agent}: codex field {key:?} cannot be represented in TOML")]
    CodexValue { agent: String, key: String },
}

/// Builds one harness's fields, retaining its warning even if a Codex value is refused.
pub fn native(
    agent: &CanonicalAgent,
    vendor: Vendor,
    resolution: &AgentResolution,
) -> (Option<PermissionLoss>, Result<NativeAgent, AgentError>) {
    let block = agent
        .blocks
        .iter()
        .find(|(v, _)| *v == vendor)
        .map(|(_, block)| block);
    let permission_key = match vendor {
        Vendor::Claude => None,
        Vendor::Codex => Some("sandbox_mode"),
        Vendor::Opencode => Some("permission"),
    };
    let loss = permission_key
        .filter(|key| {
            agent.tools.is_some()
                && block
                    .and_then(|block| block.get(&YamlValue::String((*key).to_owned())))
                    .is_none()
        })
        .map(|_| PermissionLoss {
            agent: agent.name.clone(),
            vendor,
        });

    let mut fields = YamlMapping::new();
    if vendor != Vendor::Opencode {
        fields.insert(
            YamlValue::String("name".into()),
            YamlValue::String(agent.name.clone()),
        );
    }
    fields.insert(
        YamlValue::String("description".into()),
        YamlValue::String(agent.description.clone()),
    );
    fields.insert(
        YamlValue::String("model".into()),
        YamlValue::String(resolution.model.effective.clone()),
    );
    if vendor == Vendor::Opencode {
        fields.insert(
            YamlValue::String("mode".into()),
            YamlValue::String("subagent".into()),
        );
    }
    if vendor == Vendor::Claude
        && let Some(tools) = &agent.tools
    {
        let value = match tools {
            Tools::All => YamlValue::String("*".into()),
            Tools::List(names) => {
                YamlValue::Sequence(names.iter().cloned().map(YamlValue::String).collect())
            }
        };
        fields.insert(YamlValue::String("tools".into()), value);
    }
    if let Some(block) = block {
        for (key, value) in block.iter() {
            if key != &YamlValue::String("model".into()) {
                fields.insert(key.clone(), value.clone());
            }
        }
    }
    if let Some(effort) = &resolution.effort.effective {
        let key = match vendor {
            Vendor::Claude => "effort",
            Vendor::Codex => "model_reasoning_effort",
            Vendor::Opencode => "reasoningEffort",
        };
        fields.insert(
            YamlValue::String(key.into()),
            YamlValue::String(effort.clone()),
        );
    }
    if vendor == Vendor::Codex && !agent.body.is_empty() {
        fields.insert(
            YamlValue::String("developer_instructions".into()),
            YamlValue::String(agent.body.clone()),
        );
    }
    if vendor == Vendor::Codex {
        for (key, value) in fields.iter() {
            if !matches!(key, YamlValue::String(_)) || !toml_value(value) {
                let key = match key {
                    YamlValue::String(key) => key.clone(),
                    other => format!("{other:?}"),
                };
                return (
                    loss,
                    Err(AgentError::CodexValue {
                        agent: agent.name.clone(),
                        key,
                    }),
                );
            }
        }
    }
    (
        loss,
        Ok(NativeAgent {
            vendor,
            file_stem: agent.name.clone(),
            fields: fields
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            body: (vendor != Vendor::Codex).then(|| agent.body.clone()),
        }),
    )
}

/// Resolves and builds every harness in order, delivering losses to `warn` as reached.
/// Returns the first resolution or representation failure.
pub fn project(
    agent: &CanonicalAgent,
    tiers: &TierTable,
    overrides: &[DeclaredOverride],
    warn: &mut dyn FnMut(PermissionLoss),
) -> Result<Vec<NativeAgent>, AgentError> {
    let mut agents = Vec::new();
    for vendor in [Vendor::Claude, Vendor::Codex, Vendor::Opencode] {
        let resolution = resolve(agent, vendor, tiers, overrides)?;
        let (loss, result) = native(agent, vendor, &resolution);
        if let Some(loss) = loss {
            warn(loss);
        }
        agents.push(result?);
    }
    Ok(agents)
}

fn toml_value(value: &YamlValue) -> bool {
    match value {
        YamlValue::Null | YamlValue::Bytes(_) | YamlValue::Set(_) => false,
        YamlValue::Bool(_)
        | YamlValue::Float(_)
        | YamlValue::String(_)
        | YamlValue::Date(_)
        | YamlValue::Timestamp(_) => true,
        YamlValue::Int(int) => match int.limbs() {
            [] | [_] => true,
            [low, high] => {
                *high < 0x8000_0000 || (int.is_negative() && *high == 0x8000_0000 && *low == 0)
            }
            _ => false,
        },
        YamlValue::Sequence(items) => items.iter().all(toml_value),
        YamlValue::Mapping(mapping) => mapping
            .iter()
            .all(|(key, value)| matches!(key, YamlValue::String(_)) && toml_value(value)),
        // YAML ordered maps and pairs are lists of pairs, not mappings.
        YamlValue::Omap(pairs) | YamlValue::Pairs(pairs) => pairs
            .iter()
            .all(|(key, value)| toml_value(key) && toml_value(value)),
    }
}
#[cfg(test)]
mod tests {
    use super::{AgentError, native, project};
    use crate::agent_models::canonical::{CanonicalAgent, Tools};
    use crate::agent_models::resolve::{
        AgentResolution, EffortLayer, EffortResolution, ModelResolution, ResolutionError,
    };
    use crate::agent_models::tiers::{ModelLayer, TierTable};
    use crate::agent_models::yaml::{YamlMapping, YamlValue};
    use crate::config_model::{AgentOverride, DeclaredOverride, DeclaredTier, Vendor, VendorModel};
    use crate::termination::ConfigFileName;

    fn text(value: &str) -> YamlValue {
        YamlValue::String(value.into())
    }

    fn fields(values: &[(&str, YamlValue)]) -> Vec<(YamlValue, YamlValue)> {
        values.iter().map(|(k, v)| (text(k), v.clone())).collect()
    }

    fn mapping(values: Vec<(YamlValue, YamlValue)>) -> YamlMapping {
        let mut result = YamlMapping::new();
        for (key, value) in values {
            result.insert(key, value);
        }
        result
    }

    fn agent() -> CanonicalAgent {
        CanonicalAgent {
            name: "alpha".into(),
            description: "canonical description".into(),
            model_tier: "sonnet".into(),
            tools: None,
            body: "Prompt\n\nwith trailing newline\n".into(),
            blocks: vec![],
        }
    }

    fn block(agent: &mut CanonicalAgent, vendor: Vendor, values: &[(&str, YamlValue)]) {
        agent.blocks.push((vendor, mapping(fields(values))));
    }

    fn resolution(effort: Option<&str>) -> AgentResolution {
        AgentResolution {
            model: ModelResolution {
                declared_tier: "sonnet".into(),
                code_default: Some("lower-priority".into()),
                tier_override: None,
                harness_block: Some("block-model".into()),
                agent_override: None,
                effective: "resolved-model".into(),
                effective_layer: ModelLayer::AgentOverride,
            },
            effort: EffortResolution {
                harness_block: None,
                agent_override: None,
                effective: effort.map(str::to_owned),
                effective_layer: if effort.is_some() {
                    EffortLayer::AgentOverride
                } else {
                    EffortLayer::Inherited
                },
            },
        }
    }

    #[test]
    fn each_harness_has_exact_field_order_and_body_location() {
        for vendor in [Vendor::Claude, Vendor::Codex, Vendor::Opencode] {
            let mut a = agent();
            a.tools = Some(Tools::List(vec!["Read".into(), "Grep".into()]));
            block(
                &mut a,
                vendor,
                &[
                    ("z", text("first")),
                    ("model", text("ignored")),
                    ("a", text("last")),
                ],
            );
            let (_, result) = native(&a, vendor, &resolution(Some("high")));
            let result = result.unwrap();
            assert_eq!(result.vendor, vendor);
            assert_eq!(result.file_stem, "alpha");
            let mut expected = match vendor {
                Vendor::Claude | Vendor::Codex => fields(&[
                    ("name", text("alpha")),
                    ("description", text("canonical description")),
                    ("model", text("resolved-model")),
                ]),
                Vendor::Opencode => fields(&[
                    ("description", text("canonical description")),
                    ("model", text("resolved-model")),
                    ("mode", text("subagent")),
                ]),
            };
            if vendor == Vendor::Claude {
                expected.push((
                    text("tools"),
                    YamlValue::Sequence(vec![text("Read"), text("Grep")]),
                ));
            }
            expected.extend(fields(&[("z", text("first")), ("a", text("last"))]));
            let effort = match vendor {
                Vendor::Claude => "effort",
                Vendor::Codex => "model_reasoning_effort",
                Vendor::Opencode => "reasoningEffort",
            };
            expected.push((text(effort), text("high")));
            if vendor == Vendor::Codex {
                expected.push((text("developer_instructions"), text(&a.body)));
                assert_eq!(result.body, None);
            } else {
                assert_eq!(result.body.as_deref(), Some(a.body.as_str()));
            }
            assert_eq!(result.fields, expected, "{vendor:?}");
        }
    }

    #[test]
    fn empty_body_and_inherited_effort_add_no_fields() {
        for vendor in [Vendor::Claude, Vendor::Codex, Vendor::Opencode] {
            let mut a = agent();
            a.body.clear();
            let (loss, result) = native(&a, vendor, &resolution(None));
            assert!(loss.is_none());
            let result = result.unwrap();
            assert_eq!(result.fields.len(), 3);
            assert_eq!(result.body, (vendor != Vendor::Codex).then(String::new));
        }
        let mut a = agent();
        a.body = " \n".into();
        let (_, result) = native(&a, Vendor::Codex, &resolution(None));
        assert_eq!(
            result.unwrap().fields.last(),
            Some(&(text("developer_instructions"), text(" \n")))
        );
    }

    #[test]
    fn blocks_replace_in_place_but_never_replace_resolved_model() {
        let mut a = agent();
        a.tools = Some(Tools::All);
        block(
            &mut a,
            Vendor::Claude,
            &[
                ("description", text("block description")),
                ("z", text("first extra")),
                ("name", text("native name")),
                ("model", YamlValue::Null),
                ("tools", YamlValue::Bool(false)),
                ("effort", text("low")),
                ("a", text("last extra")),
            ],
        );
        let (loss, result) = native(&a, Vendor::Claude, &resolution(Some("high")));
        assert!(loss.is_none());
        let result = result.unwrap();
        assert_eq!(result.file_stem, "alpha");
        assert_eq!(
            result.fields,
            fields(&[
                ("name", text("native name")),
                ("description", text("block description")),
                ("model", text("resolved-model")),
                ("tools", YamlValue::Bool(false)),
                ("z", text("first extra")),
                ("effort", text("high")),
                ("a", text("last extra")),
            ])
        );
    }

    #[test]
    fn inherited_non_string_effort_and_native_mode_are_copied_verbatim() {
        for (vendor, key) in [
            (Vendor::Claude, "effort"),
            (Vendor::Codex, "model_reasoning_effort"),
            (Vendor::Opencode, "reasoningEffort"),
        ] {
            let mut a = agent();
            block(&mut a, vendor, &[(key, YamlValue::Int(3.into()))]);
            let (_, result) = native(&a, vendor, &resolution(None));
            assert_eq!(
                result.unwrap().fields[3],
                (text(key), YamlValue::Int(3.into()))
            );
        }
        let mut a = agent();
        block(&mut a, Vendor::Opencode, &[("mode", YamlValue::Null)]);
        let (_, result) = native(&a, Vendor::Opencode, &resolution(None));
        assert_eq!(result.unwrap().fields[2], (text("mode"), YamlValue::Null));
    }

    #[test]
    fn tools_are_claude_only_unless_the_selected_block_explicitly_writes_them() {
        for tools in [
            Tools::All,
            Tools::List(vec![]),
            Tools::List(vec!["Read".into(), "Read".into()]),
        ] {
            let mut a = agent();
            a.tools = Some(tools.clone());
            let expected = match tools {
                Tools::All => text("*"),
                Tools::List(names) => YamlValue::Sequence(names.iter().map(|s| text(s)).collect()),
            };
            for vendor in [Vendor::Claude, Vendor::Codex, Vendor::Opencode] {
                let (loss, result) = native(&a, vendor, &resolution(None));
                let result = result.unwrap();
                assert_eq!(
                    result
                        .fields
                        .iter()
                        .find(|(key, _)| *key == text("tools"))
                        .map(|(_, v)| v),
                    (vendor == Vendor::Claude).then_some(&expected),
                );
                if vendor == Vendor::Claude {
                    assert!(loss.is_none());
                } else {
                    let loss = loss.unwrap();
                    assert_eq!(loss.agent, "alpha");
                    assert_eq!(loss.vendor, vendor);
                }
            }
        }
        let mut a = agent();
        block(
            &mut a,
            Vendor::Codex,
            &[("tools", text("native tools")), ("codex_only", text("x"))],
        );
        for vendor in [Vendor::Claude, Vendor::Codex, Vendor::Opencode] {
            let (loss, result) = native(&a, vendor, &resolution(None));
            assert!(loss.is_none());
            let result = result.unwrap();
            for key in ["tools", "codex_only"] {
                assert_eq!(
                    result.fields.iter().any(|(k, _)| *k == text(key)),
                    vendor == Vendor::Codex
                );
            }
        }
    }

    #[test]
    fn permission_loss_checks_key_presence_not_value_or_another_harness() {
        for (vendor, key) in [
            (Vendor::Codex, "sandbox_mode"),
            (Vendor::Opencode, "permission"),
        ] {
            for value in [
                text(""),
                text("unrelated policy"),
                YamlValue::Bool(false),
                YamlValue::Null,
            ] {
                let mut a = agent();
                a.tools = Some(Tools::List(vec![]));
                block(&mut a, vendor, &[(key, value.clone())]);
                let (loss, result) = native(&a, vendor, &resolution(None));
                assert!(loss.is_none(), "{vendor:?}: {value:?}");
                assert_eq!(
                    result.is_err(),
                    vendor == Vendor::Codex && value == YamlValue::Null
                );
                let other = if vendor == Vendor::Codex {
                    Vendor::Opencode
                } else {
                    Vendor::Codex
                };
                assert_eq!(
                    native(&a, other, &resolution(None)).0.unwrap().vendor,
                    other
                );
            }
        }
    }

    fn invalid_values() -> Vec<YamlValue> {
        vec![
            YamlValue::Null,
            YamlValue::Bytes(vec![0, 255]),
            YamlValue::Set(vec![text("member")]),
            YamlValue::Mapping(mapping(vec![(YamlValue::Int(7.into()), text("value"))])),
            YamlValue::Int((1_i128 << 64).into()),
            YamlValue::Int((i128::from(i64::MAX) + 1).into()),
            YamlValue::Int((i128::from(i64::MIN) - 1).into()),
        ]
    }

    #[test]
    fn codex_rejects_unrepresentable_values_at_any_depth_and_names_top_level_key() {
        for value in invalid_values() {
            for nested in [
                value.clone(),
                YamlValue::Sequence(vec![value.clone()]),
                YamlValue::Mapping(mapping(fields(&[(
                    "nested",
                    YamlValue::Sequence(vec![value.clone()]),
                )]))),
            ] {
                let mut a = agent();
                a.tools = Some(Tools::All);
                block(&mut a, Vendor::Codex, &[("outer", nested)]);
                let (loss, result) = native(&a, Vendor::Codex, &resolution(None));
                let loss = loss.unwrap();
                assert_eq!(loss.agent, "alpha");
                assert_eq!(loss.vendor, Vendor::Codex);
                let error = result.unwrap_err();
                assert!(
                    matches!(&error, AgentError::CodexValue { agent, key } if agent == "alpha" && key == "outer"),
                    "{error:?}"
                );
                let message = error.to_string();
                assert!(
                    message.contains("alpha") && message.contains("outer"),
                    "{message}"
                );
            }
        }
    }

    #[test]
    fn yaml_harnesses_preserve_non_string_keys_and_non_toml_values() {
        for vendor in [Vendor::Claude, Vendor::Opencode] {
            for value in invalid_values() {
                let mut a = agent();
                a.blocks.push((
                    vendor,
                    mapping(vec![(YamlValue::Bool(true), value.clone())]),
                ));
                let (_, result) = native(&a, vendor, &resolution(None));
                assert_eq!(
                    result.unwrap().fields.last(),
                    Some(&(YamlValue::Bool(true), value))
                );
            }
        }
    }

    #[test]
    fn codex_refuses_non_string_top_level_keys() {
        for key in [YamlValue::Bool(true), YamlValue::Int(17.into())] {
            let mut a = agent();
            a.blocks
                .push((Vendor::Codex, mapping(vec![(key, text("value"))])));
            let (loss, result) = native(&a, Vendor::Codex, &resolution(None));
            assert!(loss.is_none());
            let error = result.unwrap_err();
            assert!(
                matches!(&error, AgentError::CodexValue { agent, key } if agent == "alpha" && !key.is_empty())
            );
            assert!(error.to_string().contains("alpha"));
        }
    }

    #[test]
    fn codex_accepts_signed_integer_boundaries_and_nested_toml_values() {
        let value = YamlValue::Mapping(mapping(fields(&[
            ("min", YamlValue::Int(i128::from(i64::MIN).into())),
            ("max", YamlValue::Int(i128::from(i64::MAX).into())),
            (
                "array",
                YamlValue::Sequence(vec![
                    YamlValue::Bool(true),
                    text("x"),
                    YamlValue::Float(1.5),
                ]),
            ),
        ])));
        let mut a = agent();
        block(&mut a, Vendor::Codex, &[("valid", value.clone())]);
        let (_, result) = native(&a, Vendor::Codex, &resolution(None));
        assert_eq!(result.unwrap().fields[3], (text("valid"), value));
    }

    #[test]
    fn codex_body_and_effective_effort_overwrite_block_values_in_place() {
        let mut a = agent();
        block(
            &mut a,
            Vendor::Codex,
            &[
                ("developer_instructions", text("block body")),
                ("model_reasoning_effort", text("low")),
                ("last", text("x")),
            ],
        );
        let (_, result) = native(&a, Vendor::Codex, &resolution(Some("")));
        assert_eq!(
            &result.unwrap().fields[3..],
            fields(&[
                ("developer_instructions", text(&a.body)),
                ("model_reasoning_effort", text("")),
                ("last", text("x")),
            ])
        );
        a.body.clear();
        let (_, result) = native(&a, Vendor::Codex, &resolution(None));
        assert_eq!(
            result.unwrap().fields[3],
            (text("developer_instructions"), text("block body"))
        );
    }

    #[test]
    fn codex_validates_only_final_values() {
        let mut a = agent();
        block(
            &mut a,
            Vendor::Codex,
            &[
                ("model", YamlValue::Null),
                ("developer_instructions", YamlValue::Null),
                ("model_reasoning_effort", YamlValue::Null),
            ],
        );
        let (_, result) = native(&a, Vendor::Codex, &resolution(Some("high")));
        assert!(result.is_ok());
    }

    #[test]
    fn yaml_keys_keep_first_equivalent_key_and_last_value() {
        let parsed = crate::agent_models::canonical::parse(
            "---\ndescription: test\nclaude:\n  on: first\n  1: second\n---\nbody",
            "alpha",
        )
        .unwrap();
        let (_, result) = native(&parsed, Vendor::Claude, &resolution(None));
        assert_eq!(
            result.unwrap().fields.last(),
            Some(&(YamlValue::Bool(true), text("second")))
        );
    }

    #[test]
    fn project_returns_three_harnesses_and_warns_in_harness_order() {
        let mut a = agent();
        a.tools = Some(Tools::All);
        let mut warnings = vec![];
        let result = project(&a, &TierTable::build(&[]), &[], &mut |loss| {
            warnings.push((loss.agent, loss.vendor))
        })
        .unwrap();
        assert_eq!(
            result.iter().map(|n| n.vendor).collect::<Vec<_>>(),
            [Vendor::Claude, Vendor::Codex, Vendor::Opencode]
        );
        assert_eq!(
            warnings,
            [
                ("alpha".into(), Vendor::Codex),
                ("alpha".into(), Vendor::Opencode)
            ]
        );
    }

    #[test]
    fn project_unknown_tier_fails_before_any_warning() {
        let mut a = agent();
        a.model_tier = "unknown".into();
        a.tools = Some(Tools::All);
        let mut warnings = vec![];
        let error = project(&a, &TierTable::build(&[]), &[], &mut |loss| {
            warnings.push(loss)
        })
        .unwrap_err();
        assert!(
            matches!(error, AgentError::Resolution(ResolutionError::UnknownTier { agent, label, .. }) if agent == "alpha" && label == "unknown")
        );
        assert!(warnings.is_empty());
    }

    #[test]
    fn project_reports_codex_loss_before_failure_and_never_reaches_opencode() {
        let mut a = agent();
        a.tools = Some(Tools::All);
        block(&mut a, Vendor::Codex, &[("bad", YamlValue::Null)]);
        let mut warnings = vec![];
        let error = project(&a, &TierTable::build(&[]), &[], &mut |loss| {
            warnings.push((loss.agent, loss.vendor))
        })
        .unwrap_err();
        assert!(
            matches!(error, AgentError::CodexValue { agent, key } if agent == "alpha" && key == "bad")
        );
        assert_eq!(warnings, [("alpha".into(), Vendor::Codex)]);
    }

    #[test]
    fn project_keeps_prior_warning_when_later_resolution_fails() {
        let mut a = agent();
        a.tools = Some(Tools::All);
        a.model_tier = "partial".into();
        let tiers = TierTable::build(&[DeclaredTier {
            label: "partial".into(),
            cells: vec![(Vendor::Claude, "c".into()), (Vendor::Codex, "x".into())],
            source: ConfigFileName::Shared,
        }]);
        let mut warnings = vec![];
        let error = project(&a, &tiers, &[], &mut |loss| warnings.push(loss.vendor)).unwrap_err();
        assert!(matches!(
            error,
            AgentError::Resolution(ResolutionError::NoMapping {
                vendor: Vendor::Opencode,
                ..
            })
        ));
        assert_eq!(warnings, [Vendor::Codex]);
    }

    #[test]
    fn project_passes_overrides_to_resolution_and_uses_effective_values() {
        let mut a = agent();
        block(
            &mut a,
            Vendor::Codex,
            &[
                ("model", text("block model")),
                ("model_reasoning_effort", text("low")),
            ],
        );
        let overrides = [DeclaredOverride {
            agent: "alpha".into(),
            source: ConfigFileName::Local,
            value: AgentOverride::Vendors(vec![(
                Vendor::Codex,
                VendorModel {
                    model: Some("override model".into()),
                    effort: Some("high".into()),
                },
            )]),
        }];
        let result = project(&a, &TierTable::build(&[]), &overrides, &mut |_| {
            panic!("no tools, no loss")
        })
        .unwrap();
        assert_eq!(result[1].fields[2], (text("model"), text("override model")));
        assert_eq!(
            result[1].fields[3],
            (text("model_reasoning_effort"), text("high"))
        );
    }
}
