//! The rows, cell segments, legend, and copy states that `inspect agents` renders.
//!
//! It reads and writes nothing of its own beyond [`on_disk`]'s reads, and names no terminal or dashboard type.

use std::collections::BTreeMap;

use crate::Vendor;
use crate::agent_models::matrix::{AgentEntry, Matrix};
use crate::agent_models::resolve::EffortLayer;
use crate::agent_models::tiers::ModelLayer;
use crate::config_model::BUILT_IN_TIERS;
use crate::files::ReadFiles;
use crate::harness::copies::{CopyStatus, OnDisk};
use crate::termination::ConfigFileName;

const VENDORS: [Vendor; 3] = [Vendor::Claude, Vendor::Codex, Vendor::Opencode];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CellStyle {
    Dim,
    Cyan,
    White,
    Green,
    Yellow,
    Red,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Segment {
    pub text: String,
    pub style: CellStyle,
}

/// The segments of one cell; empty is a blank cell.
pub(crate) type Cell = Vec<Segment>;

#[derive(Debug)]
pub(crate) struct Row {
    pub first: String,
    pub middle: String,
    /// Claude, codex, opencode.
    pub harnesses: [Cell; 3],
}

#[derive(Debug)]
pub(crate) struct Tables {
    /// The four built-in tiers; `middle` is empty.
    pub code_defaults: Vec<Row>,
    /// Every tier label; `middle` is empty.
    pub global_overrides: Vec<Row>,
    /// One row per (extension, agent): `first` the agent, `middle` the extension.
    pub effective: Vec<Row>,
    /// Override names matching no installed agent, in matrix order.
    pub unmatched: Vec<String>,
}

/// The legend, in this order, each label in its style; two spaces between labels.
pub(crate) const LEGEND: [(&str, CellStyle); 5] = [
    ("Code Default", CellStyle::Dim),
    ("Global Override", CellStyle::Cyan),
    ("Agent Definition", CellStyle::White),
    ("Agent Override", CellStyle::Green),
    ("Inherited", CellStyle::Dim),
];

/// Each agents entry's copy state, index for index: `None` without a native agent.
pub(crate) fn on_disk(files: &dyn ReadFiles, matrix: &Matrix) -> Vec<Option<CopyStatus>> {
    let disk = OnDisk {
        files,
        root: matrix.root.clone(),
    };
    matrix
        .agents
        .iter()
        .map(|entry| {
            entry
                .native
                .as_ref()
                .map(|native| disk.status(&entry.prefix, native))
        })
        .collect()
}

pub(crate) fn tables(matrix: &Matrix, on_disk: &[Option<CopyStatus>]) -> Tables {
    Tables {
        code_defaults: code_defaults(matrix),
        global_overrides: global_overrides(matrix),
        effective: effective(matrix, on_disk),
        unmatched: matrix
            .agent_overrides
            .iter()
            .filter(|entry| !entry.matches_installed)
            .map(|entry| entry.agent.clone())
            .collect(),
    }
}

fn segment(text: &str, style: CellStyle) -> Segment {
    Segment {
        text: text.to_owned(),
        style,
    }
}

fn marker(text: &str) -> Cell {
    vec![segment(text, CellStyle::Yellow)]
}

fn column(vendor: Vendor) -> usize {
    match vendor {
        Vendor::Claude => 0,
        Vendor::Codex => 1,
        Vendor::Opencode => 2,
    }
}

fn model_style(layer: ModelLayer) -> CellStyle {
    match layer {
        ModelLayer::CodeDefault => CellStyle::Dim,
        ModelLayer::TierOverride => CellStyle::Cyan,
        ModelLayer::HarnessBlock => CellStyle::White,
        ModelLayer::AgentOverride => CellStyle::Green,
    }
}

fn effort_style(layer: EffortLayer) -> CellStyle {
    match layer {
        EffortLayer::HarnessBlock => CellStyle::White,
        EffortLayer::AgentOverride => CellStyle::Green,
        EffortLayer::Inherited => CellStyle::Dim,
    }
}

fn source(file: ConfigFileName) -> &'static str {
    match file {
        ConfigFileName::Shared => "config.toml",
        ConfigFileName::Local => "config.local.toml",
    }
}

fn code_defaults(matrix: &Matrix) -> Vec<Row> {
    BUILT_IN_TIERS
        .iter()
        .map(|(label, _)| {
            let harnesses = VENDORS.map(|vendor| {
                matrix
                    .tiers
                    .iter()
                    .find(|entry| entry.label == *label && entry.vendor == vendor)
                    .and_then(|entry| entry.cell.as_ref())
                    .and_then(|cell| cell.code_default.as_deref())
                    .map(|id| vec![segment(id, CellStyle::Dim)])
                    .unwrap_or_default()
            });
            Row {
                first: (*label).to_owned(),
                middle: String::new(),
                harnesses,
            }
        })
        .collect()
}

fn global_overrides(matrix: &Matrix) -> Vec<Row> {
    let mut tiers: BTreeMap<&str, [Option<&crate::agent_models::tiers::TierCell>; 3]> =
        BTreeMap::new();
    for entry in &matrix.tiers {
        tiers.entry(&entry.label).or_default()[column(entry.vendor)] = entry.cell.as_ref();
    }
    tiers
        .into_iter()
        .map(|(label, cells)| Row {
            first: label.to_owned(),
            middle: String::new(),
            harnesses: cells.map(|cell| match cell {
                None => marker("-"),
                Some(value) => {
                    let mut cell = vec![segment(
                        &value.effective,
                        model_style(value.effective_layer),
                    )];
                    if let Some(value) = &value.tier_override {
                        cell.push(segment(
                            &format!("  ({})", source(value.source)),
                            CellStyle::Yellow,
                        ));
                    }
                    cell
                }
            }),
        })
        .collect()
}

fn agent_cell(entry: &AgentEntry, state: Option<CopyStatus>) -> Cell {
    let value = match &entry.resolution {
        Err(_) => return vec![segment("error", CellStyle::Red)],
        Ok(value) => value,
    };
    let mut cell = vec![segment(
        &value.model.effective,
        model_style(value.model.effective_layer),
    )];
    if let Some(effort) = &value.effort.effective {
        cell.push(segment("·", CellStyle::Yellow));
        cell.push(segment(effort, effort_style(value.effort.effective_layer)));
    }
    match state {
        Some(CopyStatus::Stale) => cell.push(segment("  [stale]", CellStyle::Yellow)),
        Some(CopyStatus::Missing) => cell.push(segment("  [missing]", CellStyle::Yellow)),
        _ => {}
    }
    cell
}

fn effective(matrix: &Matrix, on_disk: &[Option<CopyStatus>]) -> Vec<Row> {
    type Entries<'a> = [Option<(&'a AgentEntry, Option<CopyStatus>)>; 3];
    let mut agents: BTreeMap<(&str, &str), Entries<'_>> = BTreeMap::new();
    for (entry, state) in matrix.agents.iter().zip(on_disk) {
        agents.entry((&entry.extension, &entry.agent)).or_default()[column(entry.vendor)] =
            Some((entry, *state));
    }
    agents
        .into_iter()
        .map(|((extension, agent), cells)| Row {
            first: agent.to_owned(),
            middle: extension.to_owned(),
            harnesses: cells.map(|cell| {
                cell.map_or_else(|| marker("-"), |(entry, state)| agent_cell(entry, state))
            }),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::Diagnostics;
    use crate::files::MemoryFiles;
    use crate::logging::Log;
    use std::path::Path;

    fn fixture(extra: &str, agents: &[(&str, &str)]) -> (MemoryFiles, Matrix) {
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
        let matrix = crate::agent_models::matrix::build(
            &files,
            Path::new("/ws"),
            &mut Diagnostics {
                err: &mut Vec::new(),
                log: Log::DEFAULT,
            },
        )
        .unwrap();
        (files, matrix)
    }

    fn cell(segments: &[(&str, CellStyle)]) -> Cell {
        segments.iter().map(|(t, s)| segment(t, *s)).collect()
    }

    fn none(matrix: &Matrix) -> Vec<Option<CopyStatus>> {
        vec![None; matrix.agents.len()]
    }

    #[test]
    fn unmatched_overrides_preserve_matrix_order() {
        let (_, mut matrix) = fixture(
            "[agent_model_overrides]\nalpha = 'sonnet'\nmissing_a = 'sonnet'\nmissing_z = 'sonnet'",
            &[("a", "")],
        );
        matrix.agent_overrides.reverse();
        assert_eq!(
            matrix
                .agent_overrides
                .iter()
                .map(|entry| (entry.agent.as_str(), entry.matches_installed))
                .collect::<Vec<_>>(),
            [("missing_z", false), ("missing_a", false), ("alpha", true)]
        );
        assert_eq!(
            tables(&matrix, &none(&matrix)).unmatched,
            ["missing_z", "missing_a"]
        );
    }

    #[test]
    fn code_defaults_list_the_built_in_tiers_dim() {
        let (_, matrix) = fixture("", &[]);
        let rows = tables(&matrix, &[]).code_defaults;
        let labels: Vec<_> = rows.iter().map(|r| r.first.as_str()).collect();
        assert_eq!(labels, BUILT_IN_TIERS.map(|(label, _)| label));
        for (row, (_, ids)) in rows.iter().zip(BUILT_IN_TIERS) {
            assert_eq!(row.middle, "");
            for (cell, id) in row.harnesses.iter().zip(ids) {
                assert_eq!(*cell, vec![segment(id, CellStyle::Dim)]);
            }
        }
    }

    #[test]
    fn global_overrides_show_layers_sources_and_unmapped_cells() {
        let (_, matrix) = fixture(
            "[model_tiers.Zed]\nclaude = 'custom'\n[model_tiers.sonnet]\nclaude = 'shared'",
            &[],
        );
        let rows = tables(&matrix, &[]).global_overrides;
        let labels: Vec<_> = rows.iter().map(|r| r.first.as_str()).collect();
        assert_eq!(labels, ["Zed", "fable", "haiku", "opus", "sonnet"]);
        assert_eq!(
            rows[0].harnesses[0],
            cell(&[
                ("custom", CellStyle::Cyan),
                ("  (config.toml)", CellStyle::Yellow)
            ])
        );
        assert_eq!(rows[0].harnesses[1], marker("-"));
        assert_eq!(rows[1].harnesses[0], cell(&[("fable", CellStyle::Dim)]));
    }

    #[test]
    fn a_local_override_names_the_local_file() {
        let (_, matrix) = fixture("", &[]);
        let mut matrix = matrix;
        for entry in &mut matrix.tiers {
            if entry.label == "opus" && entry.vendor == Vendor::Claude {
                let cell = entry.cell.as_mut().unwrap();
                cell.tier_override = Some(crate::agent_models::tiers::SourcedValue {
                    value: "local-opus".to_owned(),
                    source: ConfigFileName::Local,
                });
                cell.effective = "local-opus".to_owned();
                cell.effective_layer = ModelLayer::TierOverride;
            }
        }
        let row = tables(&matrix, &[])
            .global_overrides
            .into_iter()
            .find(|r| r.first == "opus")
            .unwrap();
        assert_eq!(
            row.harnesses[0],
            cell(&[
                ("local-opus", CellStyle::Cyan),
                ("  (config.local.toml)", CellStyle::Yellow)
            ])
        );
    }

    #[test]
    fn effective_cells_carry_effort_stale_errors_and_missing_harnesses() {
        let (_, mut matrix) = fixture(
            "",
            &[
                ("a", "claude: {model: first}"),
                ("b", "model: unknown\nclaude: {model: later, effort: high}"),
                ("c", "name: zulu"),
            ],
        );
        matrix
            .agents
            .retain(|e| !(e.agent == "zulu" && e.vendor == Vendor::Codex));
        let mut states = none(&matrix);
        let stale = matrix
            .agents
            .iter()
            .rposition(|e| e.agent == "alpha" && e.vendor == Vendor::Claude)
            .unwrap();
        states[stale] = Some(CopyStatus::Stale);
        let rows = tables(&matrix, &states).effective;
        assert_eq!(rows.len(), 2);
        assert_eq!(
            (rows[0].first.as_str(), rows[0].middle.as_str()),
            ("alpha", "ext")
        );
        let model = &rows[0].harnesses[0];
        assert!(model[0].text == "later");
        assert_eq!(
            model[1..],
            [
                segment("·", CellStyle::Yellow),
                segment("high", CellStyle::White),
                segment("  [stale]", CellStyle::Yellow),
            ]
        );
        assert_eq!(rows[0].harnesses[1], cell(&[("error", CellStyle::Red)]));
        assert_eq!(rows[1].first, "zulu");
        assert_eq!(rows[1].harnesses[1], marker("-"));
    }

    #[test]
    fn an_inherited_effort_adds_no_separator_and_missing_is_marked() {
        let (_, matrix) = fixture("", &[("a", "name: alpha")]);
        let mut states = none(&matrix);
        states[0] = Some(CopyStatus::Missing);
        let rows = tables(&matrix, &states).effective;
        assert_eq!(rows.len(), 1);
        let first = &rows[0].harnesses[0];
        assert_eq!(first.len(), 2);
        assert_eq!(first[1], segment("  [missing]", CellStyle::Yellow));
        assert!(rows[0].harnesses[1].iter().all(|s| s.text != "·"));
    }

    #[test]
    fn on_disk_is_none_without_a_native_agent_and_answers_status_otherwise() {
        let (files, matrix) = fixture("", &[("a", "name: alpha"), ("b", "model: unknown")]);
        let states = on_disk(&files, &matrix);
        assert_eq!(states.len(), matrix.agents.len());
        let disk = OnDisk {
            files: &files,
            root: matrix.root.clone(),
        };
        for (entry, state) in matrix.agents.iter().zip(&states) {
            match &entry.native {
                None => assert_eq!(*state, None),
                Some(native) => {
                    assert_eq!(*state, Some(disk.status(&entry.prefix, native)));
                }
            }
        }
        assert!(matrix.agents.iter().any(|e| e.native.is_none()));
        assert!(matrix.agents.iter().any(|e| e.native.is_some()));
    }

    #[test]
    fn the_legend_holds_the_five_labels_in_order() {
        assert_eq!(
            LEGEND,
            [
                ("Code Default", CellStyle::Dim),
                ("Global Override", CellStyle::Cyan),
                ("Agent Definition", CellStyle::White),
                ("Agent Override", CellStyle::Green),
                ("Inherited", CellStyle::Dim),
            ]
        );
    }
}
