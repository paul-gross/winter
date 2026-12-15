---
id: inspect/agents
title: Agent model and effort inspection
---

`winter-workspace inspect agents` inspects the tier table, configured agent overrides, and known agents' model and effort for
`claude`, `codex`, and `opencode`. Add `--json` for one JSON document on one line. Inspection reloads configuration,
writes no files, and does not install or repair harness copies.

The human result shows Code defaults, Global overrides, and an Effective matrix. An inherited effort has no effort
suffix; a failed cell shows `error`. No adopted agents produces `(no installed agents)`.
The shipped Codex defaults include `fable` = `gpt-6.3-astra` and `opus` = `gpt-6.2-sol`, intentionally updated from
the pinned reference. See Code defaults or `winter-workspace inspect agents --json` for the full built-in table;
`[model_tiers]` overrides it.
Successful cells show `[stale]` or `[missing]` when their installed copy differs from the bytes `setup` would write,
or is absent or unreadable, respectively. An in-sync copy has no marker. Inspection follows symbolic links.

## Agent input

Known agents come from extensions adopted for agents under the configured `adopt_extensions` mode; `none` yields no
agents. The manifest's `agents_dir`, when declared, selects the directory. Otherwise the first existing directory of
`agents` and `.claude/agents` is used. Only immediate, case-sensitive `.md` files other than `README.md` are read,
sorted by name; subdirectories are not walked.

An agent is UTF-8 Markdown with YAML mapping frontmatter. `description` must be a non-empty string. `name` defaults
to the filename stem when absent or false-like; the chosen name must not contain `/` or `\`, or equal `.` or `..`.
`model` is a non-empty tier label, defaulting to `sonnet` when absent or null, not a vendor model id. `tools`, when
set, is `"*"` or a list of strings, not a comma-separated string. The optional `claude`, `codex`, and `opencode`
blocks must be mappings. Quote YAML strings such as `"no"` that would otherwise be read as booleans.

Unreadable or invalid agent files are skipped with warnings. Override matching uses the canonical agent name exactly,
not the installed name `<prefix>-<name>`. Duplicate names remain separate entries.

## Resolution and provenance

For each harness, model precedence from highest to lowest is:

1. `[agent_model_overrides]` for that agent and harness.
2. The agent's harness block's string `model`.
3. The effective tier cell: `[model_tiers]` overrides the built-in code default.

A tier-form agent override resolves its label separately for each harness. A vendor-form model is a concrete id even
when spelled like a tier label. A tier-form override without a mapping fails the cell even if a lower layer could
supply a model. Without a higher model layer, an unknown declared tier or unmapped cell also fails.

Effort resolves independently: an agent override's effort wins over the harness block's string effort; otherwise it
is inherited and no explicit effort is selected. The block keys are `effort` for Claude, `model_reasoning_effort`
for Codex, and `reasoningEffort` for OpenCode. A model-only override preserves the block's effort; an effort-only
override preserves the model. Non-string model and effort values do not contribute resolution layers. Native-field
handling can still preserve a non-string effort or report an error; inherited resolution is not native-field validation.
No layer checks model ids or effort values with the vendor.

The result records contributing layers even when they lose. Configuration provenance names `config.toml` or
`config.local.toml`. Model layer names are `code_default`, `tier_override`, `harness_block`, and `agent_override`;
effort layer names are `harness_block`, `agent_override`, and `inherited`.

## JSON fields

The document has three arrays:

- `tiers`: entries with `label`, `harness`, `code_default`, `tier_override`, `effective`, and `effective_layer`.
  `tier_override` is `{ "value", "source" }` or null. An unmapped cell has all four value/layer fields null.
- `agent_overrides`: entries with `agent`, `source`, `matches_installed`, `tier`, and `harnesses`. `tier` is the
  tier-form label or null. `harnesses` has `claude`, `codex`, and `opencode` keys; each value is null when inapplicable,
  or an object with `model`, `effort`, and `error`. On failure, `error` is a message and model and effort are null.
- `agents`: entries with `agent`, `extension`, `installed_name`, `harness`, `model`, `effort`, `error`, and `on_disk`.
  `on_disk` is `in_sync`, `stale`, or `missing` for successful cells and null for failed cells.
  A successful `model` has `declared_tier`, `code_default`, `tier_override`, `harness_block`, `agent_override`,
  `effective`, and `effective_layer`. Its `agent_override` is `{ "value", "tier", "source" }` or null.
  A successful `effort` has `harness_block`, `agent_override`, `effective`, and `effective_layer`; its override is
  `{ "value", "source" }` or null. Inherited effort has `effective: null` and `effective_layer: "inherited"`.
  Inapplicable layers are null, not omitted. A failed agent cell has model and effort null and an error message.

Tiers are ordered by label, then Claude, Codex, OpenCode; overrides by agent name; agents by harness, then discovery
order. JSON key order is not a contract.

## Failures and unmatched overrides

Resolution or native-field failures affect only their agent/harness cell; other cells remain, and inspection exits 0.
A configuration-load failure exits 1 instead. Invalid tier or override declarations, including a tier-form override
naming an unknown label, are configuration errors rather than failed cells.

An override naming no known agent has `matches_installed: false`; under adoption mode `none`, every override is
unmatched. Human mode also warns on stderr with the unmatched names. JSON mode suppresses that summary warning,
not diagnostic warnings about unreadable inputs or failed override resolution. Stdout holds only the JSON document;
warnings stay on stderr. `matches_installed` describes matching discovered agents, not the health of installed copies.
