//! Read-only model and effort inspection.

use std::collections::BTreeMap;

use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{Value, json};

use crate::Vendor;
use crate::agent_models::matrix::{self, AgentEntry, Matrix};
use crate::agent_models::resolve::{AgentResolution, EffortLayer};
use crate::agent_models::tiers::{ModelLayer, SourcedValue};
use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::harness::copies::{CopyStatus, OnDisk};
use crate::output;
use crate::registry::Registration;
use crate::termination::{ConfigFileName, Termination};

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

const VENDORS: [Vendor; 3] = [Vendor::Claude, Vendor::Codex, Vendor::Opencode];
const DEFAULT_TIER_ORDER: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Inspect agent models and effort per harness")
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print the result as one JSON document"),
        )
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let mut diagnostics = Diagnostics {
        err: &mut *cx.err,
        log: cx.log,
    };
    let matrix = match matrix::build(cx.files, cx.cwd, &mut diagnostics) {
        Ok(matrix) => matrix,
        Err(error) => return Termination::Config(Box::new(error)),
    };
    let disk = OnDisk {
        files: cx.files,
        root: matrix.root.clone(),
    };
    let states: Vec<_> = matrix
        .agents
        .iter()
        .map(|entry| {
            entry
                .native
                .as_ref()
                .map(|native| disk.status(&entry.prefix, native))
        })
        .collect();
    if matches.get_flag("json") {
        output::document(cx.out, &document(&matrix, &states))
    } else {
        let ending = output::text(cx.out, &text(&matrix, &states, cx.out_is_terminal));
        if matches!(ending, Termination::Success) {
            matrix::report_unmatched(&matrix, &mut diagnostics);
        }
        ending
    }
}

fn harness(vendor: Vendor) -> &'static str {
    match vendor {
        Vendor::Claude => "claude",
        Vendor::Codex => "codex",
        Vendor::Opencode => "opencode",
    }
}

fn column(vendor: Vendor) -> usize {
    match vendor {
        Vendor::Claude => 0,
        Vendor::Codex => 1,
        Vendor::Opencode => 2,
    }
}

fn model_layer(layer: ModelLayer) -> &'static str {
    match layer {
        ModelLayer::CodeDefault => "code_default",
        ModelLayer::TierOverride => "tier_override",
        ModelLayer::HarnessBlock => "harness_block",
        ModelLayer::AgentOverride => "agent_override",
    }
}

fn effort_layer(layer: EffortLayer) -> &'static str {
    match layer {
        EffortLayer::HarnessBlock => "harness_block",
        EffortLayer::AgentOverride => "agent_override",
        EffortLayer::Inherited => "inherited",
    }
}

fn sourced(value: &Option<SourcedValue>) -> Value {
    value.as_ref().map_or(
        Value::Null,
        |v| json!({"value": v.value, "source": source(v.source)}),
    )
}

fn source(file: ConfigFileName) -> &'static str {
    match file {
        ConfigFileName::Shared => "config.toml",
        ConfigFileName::Local => "config.local.toml",
    }
}

fn resolution(value: &AgentResolution) -> (Value, Value) {
    let model = &value.model;
    let effort = &value.effort;
    (
        json!({
            "declared_tier": model.declared_tier,
            "code_default": model.code_default,
            "tier_override": sourced(&model.tier_override),
            "harness_block": model.harness_block,
            "agent_override": model.agent_override.as_ref().map(|v| json!({
                "value": v.value, "tier": v.tier, "source": source(v.source),
            })),
            "effective": model.effective,
            "effective_layer": model_layer(model.effective_layer),
        }),
        json!({
            "harness_block": effort.harness_block,
            "agent_override": sourced(&effort.agent_override),
            "effective": effort.effective,
            "effective_layer": effort_layer(effort.effective_layer),
        }),
    )
}

fn document(matrix: &Matrix, states: &[Option<CopyStatus>]) -> Value {
    let tiers: Vec<_> = matrix
        .tiers
        .iter()
        .map(|entry| {
            let cell = entry.cell.as_ref();
            json!({
                "label": entry.label,
                "harness": harness(entry.vendor),
                "code_default": cell.and_then(|c| c.code_default.as_ref()),
                "tier_override": cell.map_or(Value::Null, |c| sourced(&c.tier_override)),
                "effective": cell.map(|c| &c.effective),
                "effective_layer": cell.map(|c| model_layer(c.effective_layer)),
            })
        })
        .collect();
    let overrides: Vec<_> = matrix
        .agent_overrides
        .iter()
        .map(|entry| {
            let harnesses: serde_json::Map<String, Value> = entry
                .harnesses
                .iter()
                .map(|(vendor, cell)| {
                    (
                        harness(*vendor).to_owned(),
                        cell.as_ref().map_or(Value::Null, |c| {
                            json!({
                                "model": c.model, "effort": c.effort,
                                "error": c.error.as_ref().map(ToString::to_string),
                            })
                        }),
                    )
                })
                .collect();
            json!({
                "agent": entry.agent, "source": source(entry.source),
                "matches_installed": entry.matches_installed, "tier": entry.tier,
                "harnesses": harnesses,
            })
        })
        .collect();
    let agents: Vec<_> = matrix
        .agents
        .iter()
        .zip(states)
        .map(|(entry, state)| {
            let (model, effort, error) = match &entry.resolution {
                Ok(value) => {
                    let (model, effort) = resolution(value);
                    (model, effort, None)
                }
                Err(error) => (Value::Null, Value::Null, Some(error.to_string())),
            };
            json!({
                "agent": entry.agent, "extension": entry.extension,
                "installed_name": entry.installed_name, "harness": harness(entry.vendor),
                "model": model, "effort": effort, "error": error,
                "on_disk": state.map(|s| match s {
                    CopyStatus::InSync => "in_sync",
                    CopyStatus::Stale => "stale",
                    CopyStatus::Missing => "missing",
                }),
            })
        })
        .collect();
    json!({"tiers": tiers, "agent_overrides": overrides, "agents": agents})
}

// Keep the visible text separately so escape sequences never affect column widths.
#[derive(Default)]
struct Cell {
    plain: String,
    styled: String,
}

type AgentCells<'a> = [Option<(&'a AgentEntry, Option<CopyStatus>)>; 3];

impl Cell {
    fn new(text: &str) -> Self {
        Self {
            plain: text.to_owned(),
            styled: text.to_owned(),
        }
    }

    fn push(&mut self, text: &str, style: &str, terminal: bool) {
        self.plain.push_str(text);
        if terminal {
            self.styled.push_str(&format!("\x1b[{style}m{text}\x1b[0m"));
        } else {
            self.styled.push_str(text);
        }
    }
}

fn style(layer: ModelLayer) -> &'static str {
    match layer {
        ModelLayer::CodeDefault => "2",
        ModelLayer::TierOverride => "36",
        ModelLayer::HarnessBlock => "37",
        ModelLayer::AgentOverride => "32",
    }
}

fn marker(text: &str, terminal: bool) -> Cell {
    let mut cell = Cell::default();
    cell.push(text, "33", terminal);
    cell
}

fn agent_cell(entry: &AgentEntry, state: Option<CopyStatus>, terminal: bool) -> Cell {
    let mut cell = Cell::default();
    match &entry.resolution {
        Err(_) => cell.push("error", "31", terminal),
        Ok(value) => {
            cell.push(
                &value.model.effective,
                style(value.model.effective_layer),
                terminal,
            );
            if let Some(effort) = &value.effort.effective {
                cell.push("·", "33", terminal);
                let style = match value.effort.effective_layer {
                    EffortLayer::HarnessBlock => "37",
                    EffortLayer::AgentOverride => "32",
                    EffortLayer::Inherited => "2",
                };
                cell.push(effort, style, terminal);
            }
            match state {
                Some(CopyStatus::Stale) => cell.push("  [stale]", "33", terminal),
                Some(CopyStatus::Missing) => cell.push("  [missing]", "33", terminal),
                _ => {}
            }
        }
    }
    cell
}

fn table(rows: &[Vec<Cell>]) -> String {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<_> = (0..columns)
        .map(|i| {
            rows.iter()
                .filter_map(|r| r.get(i))
                .map(|c| c.plain.chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut text = String::new();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            text.push_str(&cell.styled);
            if i + 1 < row.len() {
                text.extend(std::iter::repeat_n(
                    ' ',
                    widths[i] - cell.plain.chars().count() + 2,
                ));
            }
        }
        text.push('\n');
    }
    text
}

fn header(first: &[&str]) -> Vec<Cell> {
    first
        .iter()
        .copied()
        .chain(VENDORS.map(harness))
        .map(Cell::new)
        .collect()
}

fn text(matrix: &Matrix, states: &[Option<CopyStatus>], terminal: bool) -> String {
    let mut defaults = vec![header(&["tier"])];
    for label in DEFAULT_TIER_ORDER {
        let mut row = vec![Cell::new(label)];
        for vendor in VENDORS {
            let mut cell = Cell::default();
            if let Some(id) = matrix
                .tiers
                .iter()
                .find(|entry| entry.label == label && entry.vendor == vendor)
                .and_then(|entry| entry.cell.as_ref())
                .and_then(|cell| cell.code_default.as_deref())
            {
                cell.push(id, "2", terminal);
            }
            row.push(cell);
        }
        defaults.push(row);
    }
    let mut tiers: BTreeMap<&str, [Option<&crate::agent_models::tiers::TierCell>; 3]> =
        BTreeMap::new();
    for entry in &matrix.tiers {
        let index = column(entry.vendor);
        tiers.entry(&entry.label).or_default()[index] = entry.cell.as_ref();
    }
    let mut overrides = vec![header(&["tier"])];
    for (label, cells) in tiers {
        let mut row = vec![Cell::new(label)];
        for cell in cells {
            row.push(match cell {
                None => marker("-", terminal),
                Some(value) => {
                    let mut cell = Cell::default();
                    cell.push(&value.effective, style(value.effective_layer), terminal);
                    if let Some(value) = &value.tier_override {
                        cell.push(&format!("  ({})", source(value.source)), "33", terminal);
                    }
                    cell
                }
            });
        }
        overrides.push(row);
    }
    let mut agents: BTreeMap<(&str, &str), AgentCells<'_>> = BTreeMap::new();
    for (entry, state) in matrix.agents.iter().zip(states) {
        let index = column(entry.vendor);
        agents.entry((&entry.extension, &entry.agent)).or_default()[index] = Some((entry, *state));
    }
    let effective = if agents.is_empty() {
        "(no installed agents)\n".to_owned()
    } else {
        let mut rows = vec![header(&["agent", "extension"])];
        for ((extension, agent), cells) in agents {
            let mut row = vec![Cell::new(agent), Cell::new(extension)];
            row.extend(cells.map(|cell| {
                cell.map_or_else(
                    || marker("-", terminal),
                    |(e, state)| agent_cell(e, state, terminal),
                )
            }));
            rows.push(row);
        }
        table(&rows)
    };
    let mut legend = Cell::default();
    for (i, (label, style)) in [
        ("Code Default", "2"),
        ("Global Override", "36"),
        ("Agent Definition", "37"),
        ("Agent Override", "32"),
        ("Inherited", "2"),
    ]
    .into_iter()
    .enumerate()
    {
        if i != 0 {
            legend.push("  ", "0", false);
        }
        legend.push(label, style, terminal);
    }
    format!(
        "Code defaults\n{}\nGlobal overrides\n{}\nEffective matrix\n{}\nLegend\n{}\n",
        table(&defaults),
        table(&overrides),
        effective,
        legend.styled
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use std::path::Path;

    fn text(matrix: &Matrix, terminal: bool) -> String {
        super::text(matrix, &vec![None; matrix.agents.len()], terminal)
    }

    fn document(matrix: &Matrix) -> Value {
        super::document(matrix, &vec![None; matrix.agents.len()])
    }

    fn fixture(extra: &str, agents: &[(&str, &str)]) -> Matrix {
        let mut files = MemoryFiles::default()
            .with(
                "/ws/.winter/config.toml",
                format!("{extra}\n[[standalone_repository]]\nname = 'ext'\n").as_bytes(),
            )
            .with("/ws/ext/winter-ext.toml", b"prefix = 'p'");
        for (file, fields) in agents {
            files = files.with(
                &format!("/ws/ext/agents/{file}.md"),
                format!("---\nname: alpha\ndescription: d\n{fields}\n---\nbody").as_bytes(),
            );
        }
        matrix::build(
            &files,
            Path::new("/ws"),
            &mut Diagnostics {
                err: &mut Vec::new(),
                log: Log::DEFAULT,
            },
        )
        .unwrap()
    }

    #[test]
    fn arguments_accept_only_the_json_flag() {
        args(clap::Command::new("agents")).debug_assert();
        let parse = |args_: &[&str]| {
            args(clap::Command::new("agents").no_binary_name(true)).try_get_matches_from(args_)
        };
        assert!(!parse(&[]).unwrap().get_flag("json"));
        assert!(parse(&["--json"]).unwrap().get_flag("json"));
        assert!(parse(&["alpha"]).is_err());
        assert!(parse(&["--json", "--json"]).is_err());
    }

    #[test]
    fn human_defaults_are_builtin_order_and_global_rows_are_sorted() {
        let matrix = fixture(
            "[model_tiers.Zed]\nclaude = 'custom'\n[model_tiers.sonnet]\nclaude = 'shared'",
            &[],
        );
        let rendered = text(&matrix, false);
        let (defaults, rest) = rendered.split_once("Global overrides\n").unwrap();
        let positions: Vec<_> = DEFAULT_TIER_ORDER
            .iter()
            .map(|label| defaults.find(label).unwrap())
            .collect();
        assert!(positions.windows(2).all(|p| p[0] < p[1]));
        for entry in &matrix.tiers {
            if let Some(id) = entry
                .cell
                .as_ref()
                .and_then(|cell| cell.code_default.as_deref())
            {
                assert!(defaults.contains(id));
            }
        }
        assert!(rest.find("Zed").unwrap() < rest.find("fable").unwrap());
        assert!(rest.contains("custom  (config.toml)"));
        assert!(rest.contains("shared  (config.toml)"));
        let custom = rest.lines().find(|line| line.starts_with("Zed ")).unwrap();
        assert_eq!(
            custom.split_whitespace().collect::<Vec<_>>(),
            ["Zed", "custom", "(config.toml)", "-", "-"]
        );
        assert!(rendered.contains("Effective matrix\n(no installed agents)\n\nLegend\n"));
        assert!(!rendered.contains('\x1b'));
    }

    #[test]
    fn human_cells_use_later_duplicates_errors_missing_and_sorted_rows() {
        let mut matrix = fixture(
            "",
            &[
                ("a", "claude: {model: first}"),
                ("b", "model: unknown\nclaude: {model: later, effort: high}"),
                ("c", "name: zulu"),
            ],
        );
        // Retain a second row while removing its codex cell to exercise an absent cell.
        matrix
            .agents
            .retain(|e| !(e.agent == "zulu" && e.vendor == Vendor::Codex));
        let rendered = text(&matrix, false);
        let effective = rendered.split_once("Effective matrix\n").unwrap().1;
        let row = effective.lines().find(|l| l.starts_with("alpha ")).unwrap();
        assert_eq!(
            row.split_whitespace().collect::<Vec<_>>(),
            ["alpha", "ext", "later·high", "error", "error"]
        );
        assert!(!effective.contains("first"));
        assert_eq!(
            effective
                .lines()
                .filter(|l| l.starts_with("alpha "))
                .count(),
            1
        );
        let zulu = effective.lines().find(|l| l.starts_with("zulu ")).unwrap();
        assert!(zulu.split_whitespace().any(|v| v == "-"));
        assert!(effective.find("alpha").unwrap() < effective.find("zulu").unwrap());
    }

    #[test]
    fn json_keeps_provenance_nulls_errors_and_all_duplicate_cells() {
        let matrix = fixture(
            "[model_tiers.Zed]\nclaude = 'custom'\n[model_tiers.sonnet]\nclaude = 'shared'\n[agent_model_overrides]\nghost = 'Zed'\nalpha = {claude = {model = 'winner', effort = 'high'}}",
            &[
                ("a", "claude: {model: defined, effort: low}"),
                ("b", "model: unknown"),
            ],
        );
        let doc = document(&matrix);
        assert_eq!(doc.as_object().unwrap().len(), 3);
        assert_eq!(
            doc["tiers"][1],
            json!({
                "label": "Zed", "harness": "codex", "code_default": null,
                "tier_override": null, "effective": null, "effective_layer": null,
            })
        );
        assert_eq!(doc["agents"].as_array().unwrap().len(), 6);
        let first = &doc["agents"][0];
        assert_eq!(first["installed_name"], "p-alpha");
        assert_eq!(first["extension"], "ext");
        assert_eq!(first["harness"], "claude");
        assert_eq!(
            first["model"],
            json!({
                "declared_tier": "sonnet", "code_default": "sonnet",
                "tier_override": {"value": "shared", "source": "config.toml"},
                "harness_block": "defined",
                "agent_override": {"value": "winner", "tier": null, "source": "config.toml"},
                "effective": "winner", "effective_layer": "agent_override",
            })
        );
        assert_eq!(
            first["effort"],
            json!({
                "harness_block": "low",
                "agent_override": {"value": "high", "source": "config.toml"},
                "effective": "high", "effective_layer": "agent_override",
            })
        );
        assert!(first["error"].is_null());
        let failed = &doc["agents"][3];
        assert!(failed["model"].is_null() && failed["effort"].is_null());
        assert!(failed["error"].as_str().unwrap().contains("unknown"));
        assert_eq!(doc["agents"][2]["effort"]["effective_layer"], "inherited");
        assert!(doc["agents"][2]["effort"]["effective"].is_null());
        let overrides = &doc["agent_overrides"];
        assert_eq!(overrides[0]["matches_installed"], true);
        assert!(overrides[0]["harnesses"]["codex"].is_null());
        assert_eq!(overrides[1]["source"], "config.toml");
        assert_eq!(overrides[1]["matches_installed"], false);
        assert_eq!(overrides[1]["tier"], "Zed");
        assert_eq!(
            overrides[1]["harnesses"]["claude"],
            json!({"model": "custom", "effort": null, "error": null})
        );
        assert!(overrides[1]["harnesses"]["codex"]["error"].is_string());
        assert!(overrides[1]["harnesses"]["codex"]["model"].is_null());
    }

    #[test]
    fn styling_is_terminal_only_and_does_not_change_alignment() {
        let matrix = fixture(
            "[model_tiers.sonnet]\nclaude = 'global'\n[agent_model_overrides]\nalpha = {opencode = {effort = 'high'}}",
            &[("a", "codex: {model: defined}")],
        );
        let plain = text(&matrix, false);
        let styled = text(&matrix, true);
        for code in ["2", "36", "37", "32", "33"] {
            assert!(styled.contains(&format!("\x1b[{code}m")));
        }
        let mut stripped = styled;
        for code in ["0", "2", "36", "37", "32", "33"] {
            stripped = stripped.replace(&format!("\x1b[{code}m"), "");
        }
        assert_eq!(stripped, plain);
        let failed = fixture("", &[("a", "model: unknown")]);
        assert!(text(&failed, true).contains("\x1b[31merror\x1b[0m"));
    }
}
