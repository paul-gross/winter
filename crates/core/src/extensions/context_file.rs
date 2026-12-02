//! The workspace's `AGENTS.winter.md`: one row for each extension or context-only repository that delivers
//! context, which the workspace's authored `AGENTS.md` imports.
//!
//! Row selection reads through the file read port alone; the file's content and the decision over its current
//! bytes are pure, and [`render`] is the shell that writes once and reports.

use std::path::Path;

use super::{Contribution, Extension, ExtensionSet, adopts, load_manifest};
use crate::config_model::{AdoptExtensions, LoadMode, Workspace};
use crate::files::ReadFiles;
use crate::init_events::{Action, Emit, InitEvent};
use crate::ports::Ports;
use crate::termination::{RepoMessage, Termination};

/// The file at the workspace root.
pub(crate) const CONTEXT_FILE: &str = "AGENTS.winter.md";

const REPO: &str = "winter-extensions";
const DEFAULT_ENTRIES: [&str; 3] = ["index.md", "AGENTS.md", "context/index.md"];
const HEADER: &str = "# Path notation resolution";
const ENV_NOTE: &str = "`<env>` below binds to the feature-env directory you are working in; from the workspace root, where no env is bound, read the source checkout at `projects/<name>/` instead.";

/// How a row's entry reaches a reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowKind {
    Eager,
    Lazy,
    Project,
}

/// One extension's line of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub name: String,
    pub kind: RowKind,
    pub text: String,
}

/// What selecting the rows found, besides the rows: the events that do not fail the run.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Selection {
    pub rows: Vec<Row>,
    pub events: Vec<InitEvent>,
}

/// Writes `AGENTS.winter.md` for the rows `set` yields. Answers false only when the file could not be written.
pub(crate) fn render(
    ports: &Ports<'_>,
    workspace: &Workspace,
    set: &ExtensionSet,
    emit: &mut Emit<'_>,
) -> Result<bool, Termination> {
    let mode = workspace.config.adopt_extensions;
    if mode == AdoptExtensions::None {
        return Ok(true);
    }
    let selection = select(ports.files, &workspace.root, mode, set);
    for event in selection.events {
        emit(event)?;
    }
    let Some(content) = content(&selection.rows) else {
        return Ok(true);
    };
    let path = workspace.root.join(CONTEXT_FILE);
    let mut utf8 = true;
    let written = ports
        .writer
        .update(&path, &mut |current| match decide(current, &content) {
            Decision::Write(bytes) => Some(bytes),
            Decision::Keep => None,
            Decision::NotUtf8 => {
                utf8 = false;
                None
            }
        });
    let cause = match written {
        Ok(_) if !utf8 => "existing file is not UTF-8".to_owned(),
        Ok(true) => {
            let mut names: Vec<&str> = selection.rows.iter().map(|row| row.name.as_str()).collect();
            names.sort_unstable();
            emit(InitEvent::RepoAction {
                repo: REPO.to_owned(),
                location: path.display().to_string(),
                action: Action::AgentsWinterUpdated,
                detail: names.join(", "),
            })?;
            return Ok(true);
        }
        Ok(false) => return Ok(true),
        Err(cause) => cause.to_string(),
    };
    emit(InitEvent::RepoError {
        repo: REPO.to_owned(),
        error: format!("{CONTEXT_FILE} — {cause}"),
    })?;
    Ok(false)
}

/// The rows of the candidates `mode` admits, and the events selecting them raised.
pub(crate) fn select(
    files: &dyn ReadFiles,
    root: &Path,
    mode: AdoptExtensions,
    set: &ExtensionSet,
) -> Selection {
    let mut selection = Selection::default();
    if mode == AdoptExtensions::None {
        return selection;
    }
    let projects = root.join("projects");
    for r in set.extensions.iter().chain(&set.context_only) {
        if !files.exists(&r.source) || !adopts(mode, r, Contribution::Context) {
            continue;
        }
        let candidates: Vec<&str> = match &r.entry {
            Some(entry) => entry.iter().map(String::as_str).collect(),
            None => DEFAULT_ENTRIES.to_vec(),
        };
        let Some(entry) = candidates
            .iter()
            .find(|candidate| files.is_file(&r.source.join(candidate)))
        else {
            if r.entry.is_some() {
                selection.events.push(InitEvent::RepoAction {
                    repo: r.name.clone(),
                    location: r.source.display().to_string(),
                    action: Action::ExtensionWarning,
                    detail: format!(
                        "no entry point found; tried {}. Rendering no {CONTEXT_FILE} bullet.",
                        candidates.join(", ")
                    ),
                });
            }
            continue;
        };
        let declared = declared(files, r, &mut selection.events);
        let project = r.source.starts_with(&projects);
        let mut load = r.load.or(declared.load).unwrap_or(if project {
            LoadMode::Lazy
        } else {
            LoadMode::Eager
        });
        if project && load == LoadMode::Eager {
            let origin = if r.load.is_some() {
                "the repo entry"
            } else {
                "winter-ext.toml"
            };
            selection.events.push(InitEvent::RepoError {
                repo: r.name.clone(),
                error: format!(
                    "{origin} — `load = \"eager\"` is not available to a project-repo extension (it has one copy per feature env; an eager import would inject the stale master copy). Rendering it lazily."
                ),
            });
            load = LoadMode::Lazy;
        }
        let described = |line: String| match &declared.description {
            Some(text) if !text.is_empty() => format!("{line} — {text}"),
            _ => line,
        };
        let name = &r.name;
        let row = if project {
            Row {
                name: name.clone(),
                kind: RowKind::Project,
                text: described(format!("- **{name}**: `<env>/{name}/{entry}`")),
            }
        } else {
            let Ok(relative) = r.source.strip_prefix(root) else {
                continue;
            };
            let relative = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            if load == LoadMode::Lazy {
                Row {
                    name: name.clone(),
                    kind: RowKind::Lazy,
                    text: described(format!("- **[{name}]({relative}/{entry})**")),
                }
            } else {
                Row {
                    name: name.clone(),
                    kind: RowKind::Eager,
                    text: format!("- **{name}**: @{relative}/{entry}"),
                }
            }
        };
        selection.rows.push(row);
    }
    selection
}

/// What a manifest contributes to a row.
#[derive(Default)]
struct Declared {
    description: Option<String>,
    load: Option<LoadMode>,
}

/// The manifest's description and load, read afresh; a failure is a non-failing event and no manifest.
fn declared(files: &dyn ReadFiles, r: &Extension, events: &mut Vec<InitEvent>) -> Declared {
    if !r.manifest {
        return Declared::default();
    }
    match load_manifest(files, r, r.manifest) {
        Ok(manifest) => Declared {
            description: manifest.description,
            load: manifest.load,
        },
        Err(error) => {
            events.push(InitEvent::RepoError {
                repo: r.name.clone(),
                error: RepoMessage::Manifest(error).to_string(),
            });
            Declared::default()
        }
    }
}

/// The file's text for `rows`, or none when there is no row.
pub(crate) fn content(rows: &[Row]) -> Option<String> {
    if rows.is_empty() {
        return None;
    }
    let of = |kind: RowKind| {
        let mut chosen: Vec<&Row> = rows.iter().filter(|row| row.kind == kind).collect();
        chosen.sort_by(|a, b| a.name.cmp(&b.name));
        chosen
            .into_iter()
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>()
    };
    let (eager, lazy, project) = (of(RowKind::Eager), of(RowKind::Lazy), of(RowKind::Project));
    let mut lines: Vec<&str> = vec![HEADER, ""];
    lines.extend(&eager);
    if !eager.is_empty() && !lazy.is_empty() {
        lines.push("");
    }
    lines.extend(&lazy);
    if !project.is_empty() {
        if !eager.is_empty() || !lazy.is_empty() {
            lines.push("");
        }
        lines.push(ENV_NOTE);
        lines.push("");
        lines.extend(&project);
    }
    Some(lines.join("\n") + "\n")
}

/// What becomes of the file holding `current`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Write(Vec<u8>),
    Keep,
    NotUtf8,
}

/// The write decision over the file's current bytes: an existing file that is not UTF-8 is left as it is, and
/// so is one that already holds `content`.
pub(crate) fn decide(current: Option<&[u8]>, content: &str) -> Decision {
    match current {
        None => Decision::Write(content.as_bytes().to_vec()),
        Some(bytes) => match std::str::from_utf8(bytes) {
            Err(_) => Decision::NotUtf8,
            Ok(text) if text == content => Decision::Keep,
            Ok(_) => Decision::Write(content.as_bytes().to_vec()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::{ExtensionKind, Membership};
    use crate::files::MemoryFiles;
    use std::path::PathBuf;

    const ROOT: &str = "/w";

    fn ext(name: &str, kind: ExtensionKind, membership: Membership) -> Extension {
        let source = match kind {
            ExtensionKind::Standalone => format!("{ROOT}/{name}"),
            ExtensionKind::Project => format!("{ROOT}/projects/{name}"),
        };
        Extension {
            name: name.into(),
            kind,
            membership,
            manifest: false,
            source: PathBuf::from(source),
            prefix: None,
            load: None,
            entry: None,
            config_dir: PathBuf::new(),
        }
    }

    fn set(extensions: Vec<Extension>, context_only: Vec<Extension>) -> ExtensionSet {
        ExtensionSet {
            extensions,
            context_only,
            opted_out: Vec::new(),
        }
    }

    fn pick(files: &MemoryFiles, mode: AdoptExtensions, set: &ExtensionSet) -> Selection {
        select(files, Path::new(ROOT), mode, set)
    }

    fn texts(selection: &Selection) -> Vec<&str> {
        selection.rows.iter().map(|row| row.text.as_str()).collect()
    }

    #[test]
    fn a_standalone_is_eager_and_a_project_lazy_by_default_as_project_row() {
        let files = MemoryFiles::default()
            .dir("/w/tools")
            .with("/w/tools/index.md", b"")
            .dir("/w/projects/api")
            .with("/w/projects/api/AGENTS.md", b"");
        let s = set(
            vec![ext("tools", ExtensionKind::Standalone, Membership::Adopted)],
            vec![],
        );
        let mut api = ext("api", ExtensionKind::Project, Membership::ContextOnly);
        api.load = Some(LoadMode::Lazy);
        let s = ExtensionSet {
            context_only: vec![api],
            ..s
        };
        let selection = pick(&files, AdoptExtensions::All, &s);
        assert_eq!(
            texts(&selection),
            [
                "- **tools**: @tools/index.md",
                "- **api**: `<env>/api/AGENTS.md`"
            ]
        );
        assert!(selection.events.is_empty());
    }

    #[test]
    fn the_entry_chain_falls_back_in_order_and_a_declared_entry_replaces_it() {
        let files = MemoryFiles::default()
            .dir("/w/a")
            .with("/w/a/context/index.md", b"")
            .dir("/w/b")
            .with("/w/b/index.md", b"");
        let a = ext("a", ExtensionKind::Standalone, Membership::Adopted);
        let mut b = ext("b", ExtensionKind::Standalone, Membership::Adopted);
        b.entry = Some(vec!["x.md".into(), "y.md".into()]);
        let selection = pick(&files, AdoptExtensions::All, &set(vec![a, b], vec![]));
        assert_eq!(texts(&selection), ["- **a**: @a/context/index.md"]);
        assert_eq!(
            selection.events,
            [InitEvent::RepoAction {
                repo: "b".into(),
                location: "/w/b".into(),
                action: Action::ExtensionWarning,
                detail:
                    "no entry point found; tried x.md, y.md. Rendering no AGENTS.winter.md bullet."
                        .into(),
            }]
        );
    }

    #[test]
    fn no_entry_and_none_declared_is_silent_and_a_missing_source_is_skipped() {
        let files = MemoryFiles::default().dir("/w/a");
        let a = ext("a", ExtensionKind::Standalone, Membership::Adopted);
        let gone = ext("gone", ExtensionKind::Standalone, Membership::Adopted);
        let selection = pick(&files, AdoptExtensions::All, &set(vec![a, gone], vec![]));
        assert_eq!(selection, Selection::default());
    }

    #[test]
    fn adoption_decides_inclusion_and_off_selects_nothing() {
        let files = MemoryFiles::default()
            .dir("/w/a")
            .with("/w/a/index.md", b"");
        let a = ext("a", ExtensionKind::Standalone, Membership::Adopted);
        let s = set(vec![a], vec![]);
        assert!(pick(&files, AdoptExtensions::None, &s).rows.is_empty());
        assert!(pick(&files, AdoptExtensions::Winter, &s).rows.is_empty());
        assert_eq!(pick(&files, AdoptExtensions::All, &s).rows.len(), 1);
        let mut none = s.extensions[0].clone();
        none.load = Some(LoadMode::None);
        let s = set(vec![none], vec![]);
        assert!(pick(&files, AdoptExtensions::All, &s).rows.is_empty());
    }

    #[test]
    fn a_declared_lazy_standalone_is_a_link_and_eager_on_a_project_is_reported_and_lazy() {
        let files = MemoryFiles::default()
            .dir("/w/tools")
            .with("/w/tools/index.md", b"")
            .dir("/w/projects/api")
            .with("/w/projects/api/index.md", b"");
        let mut tools = ext("tools", ExtensionKind::Standalone, Membership::Adopted);
        tools.load = Some(LoadMode::Lazy);
        let mut api = ext("api", ExtensionKind::Project, Membership::ContextOnly);
        api.load = Some(LoadMode::Eager);
        let selection = pick(
            &files,
            AdoptExtensions::Winter,
            &set(vec![tools], vec![api]),
        );
        assert_eq!(
            texts(&selection),
            [
                "- **[tools](tools/index.md)**",
                "- **api**: `<env>/api/index.md`"
            ]
        );
        assert!(matches!(
            &selection.events[..],
            [InitEvent::RepoError { repo, error }]
                if repo == "api" && error.starts_with("the repo entry — `load = \"eager\"`")
        ));
    }

    #[test]
    fn a_project_is_routed_by_its_path_and_a_source_outside_the_root_gives_no_row() {
        let files = MemoryFiles::default()
            .dir("/w/projects/p")
            .with("/w/projects/p/index.md", b"")
            .dir("/elsewhere/q")
            .with("/elsewhere/q/index.md", b"");
        let p = ext("p", ExtensionKind::Standalone, Membership::Adopted);
        let mut q = ext("q", ExtensionKind::Standalone, Membership::Adopted);
        q.source = PathBuf::from("/elsewhere/q");
        let mut p = p;
        p.source = PathBuf::from("/w/projects/p");
        let selection = pick(&files, AdoptExtensions::All, &set(vec![p, q], vec![]));
        assert_eq!(selection.rows.len(), 1);
        assert_eq!(selection.rows[0].kind, RowKind::Project);
        assert!(selection.events.is_empty());
    }

    #[test]
    fn a_manifest_failure_is_reported_and_the_row_renders_by_kind_defaults() {
        let files = MemoryFiles::default()
            .dir("/w/tools")
            .with("/w/tools/index.md", b"")
            .with("/w/tools/winter-ext.toml", b"invalid [");
        let mut tools = ext("tools", ExtensionKind::Standalone, Membership::Adopted);
        tools.manifest = true;
        let selection = pick(&files, AdoptExtensions::All, &set(vec![tools], vec![]));
        assert_eq!(texts(&selection), ["- **tools**: @tools/index.md"]);
        assert!(matches!(
            &selection.events[..],
            [InitEvent::RepoError { repo, .. }] if repo == "tools"
        ));
    }

    #[test]
    fn a_manifest_supplies_description_and_load() {
        let files = MemoryFiles::default()
            .dir("/w/tools")
            .with("/w/tools/index.md", b"")
            .with(
                "/w/tools/winter-ext.toml",
                b"description = 'Fixtures'\nload = 'lazy'\n",
            );
        let mut tools = ext("tools", ExtensionKind::Standalone, Membership::Adopted);
        tools.manifest = true;
        let selection = pick(&files, AdoptExtensions::Winter, &set(vec![tools], vec![]));
        assert_eq!(
            texts(&selection),
            ["- **[tools](tools/index.md)** — Fixtures"]
        );
    }

    fn row(name: &str, kind: RowKind) -> Row {
        Row {
            name: name.into(),
            kind,
            text: format!("- {name}"),
        }
    }

    #[test]
    fn content_orders_the_groups_and_separates_them() {
        assert_eq!(content(&[]), None);
        let rows = [
            row("z", RowKind::Eager),
            row("b", RowKind::Project),
            row("a", RowKind::Eager),
            row("m", RowKind::Lazy),
        ];
        assert_eq!(
            content(&rows).unwrap(),
            format!("# Path notation resolution\n\n- a\n- z\n\n- m\n\n{ENV_NOTE}\n\n- b\n")
        );
        assert_eq!(
            content(&[row("b", RowKind::Project)]).unwrap(),
            format!("# Path notation resolution\n\n{ENV_NOTE}\n\n- b\n")
        );
    }

    #[test]
    fn the_decision_over_the_current_bytes() {
        assert_eq!(decide(None, "x\n"), Decision::Write(b"x\n".to_vec()));
        assert_eq!(decide(Some(b"x\n"), "x\n"), Decision::Keep);
        assert_eq!(
            decide(Some(b"y\n"), "x\n"),
            Decision::Write(b"x\n".to_vec())
        );
        assert_eq!(decide(Some(&[0xff, 0xfe]), "x\n"), Decision::NotUtf8);
    }
}
