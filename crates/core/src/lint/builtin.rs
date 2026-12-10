//! The built-in checks `winter lint` reports under the source [`CORE`]: so far `extractability`, with the
//! Markdown walk the content checks share.
//!
//! Reads only through the file port it is handed, and returns findings: no check here fails, writes, or
//! prints.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use toml::{Table, Value};

use crate::checks::{CheckStatus, LintFinding, lines, strip};
use crate::config_file;
use crate::config_model::FileSizeLimits;
use crate::diagnostics::{self, Diagnostics, Record};
use crate::files::ReadFiles;
use crate::git;
use crate::logging::Level;
use crate::programs::{Exit, RunPrograms};
use crate::services::dispatch::DispatchPorts;
use crate::services::provider::Backend;
use crate::services::{self, ReadDeclared};
use crate::termination::repr;
use crate::workspace_files::provider_configs;

/// The source of every finding of the built-in checks.
pub const CORE: &str = "core";

/// Validate scope-qualified references in the workspace's own configuration against active providers.
pub fn required_services(
    ports: &DispatchPorts<'_>,
    diagnostics: &mut Diagnostics<'_>,
) -> Vec<LintFinding> {
    const FILE: &str = ".winter/config.toml";
    let Ok(Some(bytes)) = ports.files.read(&ports.workspace.root.join(FILE)) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let all = lines(&text);
    let mut refs = Vec::new();
    let mut i = 0;
    while i < all.len() {
        let s = all[i]
            .trim_start_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
        if let Some(rest) = s.strip_prefix("required_services") {
            let rest = rest.trim_start_matches(|c: char| {
                c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
            });
            if let Some(value) = rest.strip_prefix('=') {
                let mut value = value.to_string();
                let line = i64::try_from(i + 1).unwrap_or(i64::MAX);
                while value.contains('[') && !value.contains(']') && i + 1 < all.len() {
                    i += 1;
                    value.push(' ');
                    value.push_str(all[i]);
                }
                for quote in ['"', '\''] {
                    let mut parts = value.split(quote);
                    while parts.next().is_some() {
                        let Some(reference) = parts.next() else { break };
                        refs.push((reference.to_owned(), line));
                    }
                }
            }
        }
        i += 1;
    }
    if refs.is_empty() {
        return Vec::new();
    }
    let mut warning = None;
    let catalog = match services::active(ports) {
        Ok(active) if !active.is_empty() => {
            let mut sink = std::io::sink();
            let mut quiet = Diagnostics {
                err: &mut sink,
                log: diagnostics.log,
            };
            let index = services::declared_index(ports, &mut quiet, &active, ReadDeclared::Always);
            for entry in &index.entries {
                if let Some(Err(error)) = &entry.declared {
                    let message = format!(
                        "catalog: {} service provider — {error}",
                        entry.provider.backend().name()
                    );
                    diagnostics::record(
                        diagnostics.err,
                        diagnostics.log,
                        &Record {
                            level: Level::Debug,
                            origin: "lint",
                            message: &message,
                            only_when_switched: false,
                        },
                    );
                }
            }
            Some(services::catalog(&index))
        }
        Ok(_) => {
            let paths = Backend::ALL.map(|backend| {
                provider_configs(&ports.workspace.root, backend.name())[0]
                    .display()
                    .to_string()
            });
            warning = Some((
                "required_services references cannot be validated: no service provider is active"
                    .to_owned(),
                format!(
                    "Activate a service provider by creating its configuration file ({}), or remove the required_services declarations.",
                    paths.join(", ")
                ),
            ));
            None
        }
        Err(error) => {
            warning = Some((format!("required_services references cannot be validated: {error}"),
                "Move the provider's configuration directory to the current layout, or remove the required_services declarations.".to_owned()));
            None
        }
    };
    let mut findings = Vec::new();
    for (reference, line) in refs {
        let valid = reference
            .split_once('/')
            .filter(|(scope, name)| !scope.is_empty() && !name.is_empty());
        let (message, remediation) = if let Some((scope, name)) = valid {
            let Some(catalog) = &catalog else { continue };
            let target = format!(
                "{}/{name}",
                if scope == "workspace" {
                    "workspace"
                } else {
                    "*"
                }
            );
            if catalog.contains(&target) {
                continue;
            }
            let kind = if scope == "workspace" {
                "workspace-scoped".to_owned()
            } else {
                format!("env-scoped (scope={})", repr(scope))
            };
            let declared_scope = if scope == "workspace" {
                "workspace"
            } else {
                "project"
            };
            let mut message = format!(
                "{FILE}: unknown {kind} service {} in 'project'. No provider declares a service named {} with scope '{}'.",
                repr(&reference),
                repr(name),
                declared_scope
            );
            let mut scored: Vec<_> = catalog
                .iter()
                .map(|candidate| {
                    let other = candidate.split_once('/').map(|(_, n)| n).unwrap_or("");
                    (candidate, similarity(name, other))
                })
                .filter(|(_, score)| *score >= 0.1)
                .collect();
            scored.sort_by(|a, b| b.1.total_cmp(&a.1));
            let near: Vec<_> = scored
                .iter()
                .take(3)
                .map(|(name, _)| name.as_str())
                .collect();
            if !near.is_empty() {
                message.push_str(&format!(" Did you mean: {}?", near.join(", ")));
            }
            let names = if catalog.is_empty() {
                "(none)".to_owned()
            } else {
                catalog.join(", ")
            };
            (
                message,
                format!("Check the service name for typos. Available services: {names}"),
            )
        } else {
            (format!("{FILE}: required_services entry {} in 'project' is not a valid scope-qualified name. Expected format: 'workspace/<service>' or '<env>/<service>'.", repr(&reference)),
             "Use 'workspace/<service>' for workspace-scoped services or '<env>/<service>' for env-scoped services.".to_owned())
        };
        findings.push(LintFinding {
            source: CORE.into(),
            check: "required-services".into(),
            status: CheckStatus::Fail,
            message,
            file: Some(FILE.into()),
            line: Some(line),
            remediation: Some(remediation),
        });
    }
    if let Some((message, remediation)) = warning {
        findings.push(LintFinding {
            source: CORE.into(),
            check: "required-services".into(),
            status: CheckStatus::Warn,
            message,
            file: Some(FILE.into()),
            line: None,
            remediation: Some(remediation),
        });
    }
    findings
}

fn similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    if a.contains(b) || b.contains(a) {
        return 0.8;
    }
    let bigrams = |s: &str| {
        let chars: Vec<_> = s.chars().collect();
        chars
            .windows(2)
            .map(|w| (w[0], w[1]))
            .collect::<HashSet<_>>()
    };
    let a = bigrams(a);
    let b = bigrams(b);
    let union = a.union(&b).count();
    if union == 0 {
        0.0
    } else {
        a.intersection(&b).count() as f64 / union as f64
    }
}

/// The directories the Markdown walk does not enter.
pub(crate) const PRUNE: [&str; 6] = [
    ".git",
    ".venv",
    "node_modules",
    "__pycache__",
    ".mypy_cache",
    ".ruff_cache",
];

/// The name of the check this module holds.
const EXTRACTABILITY: &str = "extractability";

/// The name of the check of file sizes.
const FILE_SIZE: &str = "file-size";

/// The origin of the log records of the checks.
const ORIGIN: &str = "lint";

/// The files `file_size` starts the injected set from, under the root.
const INJECTED_ROOTS: [&str; 3] = ["AGENTS.md", "AGENTS.winter.md", "CLAUDE.md"];

/// How many paths one `git check-ignore` call is given.
const IGNORE_BATCH: usize = 500;

/// The manifest that names a module.
const MANIFEST: &str = "winter-ext.toml";

/// The owner of a file no manifest above it claims.
const WORKSPACE: &str = "workspace";

/// The modules that are the foundation: they may reference each other and no extension.
const CORE_MODULES: [&str; 3] = ["winter", "winter-cli", WORKSPACE];

/// The characters a reference may not directly follow, and the module name before `:/`.
static REF: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(r"(?<![A-Za-z0-9_./-])([a-z][a-z0-9-]*):/")
        .expect("the reference pattern is valid")
});

/// An `@` import and the path after it, which runs to white space or a backtick.
static IMPORT: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(r"(?<![A-Za-z0-9_])@([^\s\x1C-\x1F`]+)")
        .expect("the import pattern is valid")
});

/// The comment that marks a block as an illustration.
static MARKER: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(
        r"(?i)<!--[\s\x1C-\x1F]*winter-lint:[\s\x1C-\x1F]*example[\s\x1C-\x1F]*-->",
    )
    .expect("the marker pattern is valid")
});

/// The Markdown files under `top`: those of the directory first, links followed, then those of each
/// subdirectory that is not in [`PRUNE`] and is no symbolic link. A directory that cannot be listed, or a
/// `top` that is none, adds nothing.
pub(crate) fn walk(files: &dyn ReadFiles, top: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    walk_into(files, top, &mut found);
    found
}

fn walk_into(files: &dyn ReadFiles, top: &Path, found: &mut Vec<PathBuf>) {
    let Ok(names) = files.entries(top) else {
        return;
    };
    for name in &names {
        let path = top.join(name);
        if !files.is_dir(&path) && name.to_string_lossy().ends_with(".md") {
            found.push(path);
        }
    }
    for name in &names {
        let path = top.join(name);
        let pruned = PRUNE.iter().any(|pruned| name.as_os_str() == *pruned);
        if files.is_dir(&path) && !pruned && matches!(files.read_link(&path), Ok(None)) {
            walk_into(files, &path, found);
        }
    }
}

/// The findings of the check over the Markdown of `paths`, then one for each `requires` cycle of
/// `adjacency`, whose keys are the known modules.
pub fn extractability(
    files: &dyn ReadFiles,
    root: &Path,
    adjacency: &BTreeMap<&str, &[String]>,
    paths: &[PathBuf],
) -> Vec<LintFinding> {
    let mut run = Run {
        files,
        root,
        manifests: HashMap::new(),
        pending: Vec::new(),
    };
    let mut collected: Vec<PathBuf> = Vec::new();
    let mut taken: HashSet<PathBuf> = HashSet::new();
    for path in paths {
        if files.is_file(path) {
            if path.extension().is_some_and(|ext| ext == "md") && taken.insert(path.clone()) {
                collected.push(path.clone());
            }
        } else {
            for found in walk(files, path) {
                if taken.insert(found.clone()) {
                    collected.push(found);
                }
            }
        }
    }
    let mut findings = Vec::new();
    for file in &collected {
        run.check_file(file, adjacency, &mut findings);
        findings.append(&mut run.pending);
    }
    for cycle in cycles(adjacency) {
        findings.push(finding(
            format!("dependency cycle in `requires`: {}", cycle.join(" → ")),
            "Break the cycle — a module's requires graph must be acyclic.".to_string(),
            None,
            None,
        ));
    }
    findings
}

/// `path` relative to `root`, `/`-joined; as given when it is outside.
fn relative(files: &dyn ReadFiles, root: &Path, path: &Path) -> String {
    match files.resolve(path).strip_prefix(files.resolve(root)) {
        Ok(inside) => inside
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => path.to_string_lossy().into_owned(),
    }
}

/// The size of `text` once each run of white space is one space and each run of four or more equal
/// characters that are not alphanumeric is three: the length of the result in UTF-8 bytes.
pub fn effective_bytes(text: &str) -> usize {
    let mut collapsed = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            if !in_space {
                collapsed.push(' ');
            }
            in_space = true;
        } else {
            collapsed.push(c);
            in_space = false;
        }
    }
    let mut size = 0;
    let mut chars = collapsed.chars().peekable();
    while let Some(c) = chars.next() {
        let mut run = 1;
        while chars.next_if_eq(&c).is_some() {
            run += 1;
        }
        let kept = if run >= 4 && !c.is_alphanumeric() {
            3
        } else {
            run
        };
        size += kept * c.len_utf8();
    }
    size
}

/// The files eagerly imported from the root: those the root's `AGENTS.md`, `AGENTS.winter.md`, and `CLAUDE.md`
/// import, and those they import, each by resolved path; a root that does not exist is skipped.
fn injected_set(files: &dyn ReadFiles, root: &Path) -> HashSet<PathBuf> {
    let mut stack: Vec<PathBuf> = INJECTED_ROOTS
        .iter()
        .map(|name| root.join(name))
        .filter(|path| files.exists(path))
        .map(|path| files.resolve(&path))
        .collect();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    while let Some(path) = stack.pop() {
        if !seen.insert(path.clone()) || !files.is_file(&path) {
            continue;
        }
        let Ok(Some(bytes)) = files.read(&path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let parent = path.parent().unwrap_or(Path::new(""));
        for line in lines(&text) {
            for raw in import_paths(line) {
                let target = files.resolve(&parent.join(raw));
                if !seen.contains(&target) && files.is_file(&target) {
                    stack.push(target);
                }
            }
        }
    }
    seen
}

/// The findings of the file size check over the Markdown of `paths`: one for each file whose effective size
/// exceeds the injected threshold, for a file the root eagerly imports, or the reference threshold.
///
/// A file named by path is measured as given; a directory is walked, and what git ignores in it is not
/// measured when the directory is its own git top.
pub fn file_size(
    files: &dyn ReadFiles,
    programs: &dyn RunPrograms,
    diagnostics: &mut Diagnostics<'_>,
    root: &Path,
    limits: &FileSizeLimits,
    paths: &[PathBuf],
) -> Vec<LintFinding> {
    let mut collected: Vec<PathBuf> = Vec::new();
    let mut taken: HashSet<PathBuf> = HashSet::new();
    for path in paths {
        if files.is_file(path) {
            if path.extension().is_some_and(|ext| ext == "md") && taken.insert(files.resolve(path))
            {
                collected.push(path.clone());
            }
        } else {
            let found: Vec<PathBuf> = walk(files, path)
                .into_iter()
                .filter(|found| !taken.contains(&files.resolve(found)))
                .collect();
            for kept in ignored(files, programs, diagnostics, path, found) {
                if taken.insert(files.resolve(&kept)) {
                    collected.push(kept);
                }
            }
        }
    }
    let injected = injected_set(files, root);
    let mut findings = Vec::new();
    for file in &collected {
        let Ok(Some(bytes)) = files.read(file) else {
            continue;
        };
        let size = effective_bytes(&String::from_utf8_lossy(&bytes));
        let (kind, key, threshold) = if injected.contains(&files.resolve(file)) {
            ("injected", "injected_bytes", limits.injected_bytes)
        } else {
            ("reference", "reference_bytes", limits.reference_bytes)
        };
        if i128::try_from(size).unwrap_or(i128::MAX) <= i128::from(threshold) {
            continue;
        }
        let rel = relative(files, root, file);
        findings.push(LintFinding {
            source: CORE.to_string(),
            check: FILE_SIZE.to_string(),
            status: CheckStatus::Fail,
            message: format!(
                "{rel}: {size} effective bytes ({} raw) exceeds the {kind} threshold of {threshold} \
                 effective bytes",
                bytes.len()
            ),
            file: Some(rel),
            line: None,
            remediation: Some(format!(
                "Trim or split this file to bring it under {threshold} effective bytes — whitespace \
                 runs and repeated rule characters are already normalized away, so reformatting alone \
                 will not move it. Override the threshold in .winter/config.toml under \
                 [core_checks.file_size] {key}."
            )),
        });
    }
    findings
}

fn log(diagnostics: &mut Diagnostics<'_>, level: Level, message: &str) {
    diagnostics::record(
        diagnostics.err,
        diagnostics.log,
        &Record {
            level,
            origin: ORIGIN,
            message,
            only_when_switched: false,
        },
    );
}

/// `candidates` without the files git ignores in `top`, when `top` is its own git top; whole otherwise, and
/// for each batch git cannot answer.
fn ignored(
    files: &dyn ReadFiles,
    programs: &dyn RunPrograms,
    diagnostics: &mut Diagnostics<'_>,
    top: &Path,
    candidates: Vec<PathBuf>,
) -> Vec<PathBuf> {
    if candidates.is_empty() {
        return candidates;
    }
    let owner = git::run(programs, top, &["rev-parse", "--show-toplevel"])
        .ok()
        .filter(|finished| finished.exit.number() == 0)
        .map(|finished| String::from_utf8_lossy(&finished.stdout).trim().to_string())
        .filter(|top_level| !top_level.is_empty());
    if owner.is_none_or(|owner| files.resolve(Path::new(&owner)) != files.resolve(top)) {
        let message = format!(
            "{} is not its own git toplevel; leaving {} candidate(s) unfiltered",
            top.display(),
            candidates.len()
        );
        log(diagnostics, Level::Debug, &message);
        return candidates;
    }
    let mut dropped: HashSet<Vec<u8>> = HashSet::new();
    for batch in candidates.chunks(IGNORE_BATCH) {
        let mut args: Vec<OsString> = ["-c", "core.quotePath=false", "check-ignore"]
            .iter()
            .map(OsString::from)
            .collect();
        args.extend(
            batch
                .iter()
                .map(|path| absolute(files, path).into_os_string()),
        );
        let finished = match git::run(programs, top, &args) {
            Ok(done) if matches!(done.exit, Exit::Code(0 | 1)) => done,
            other => {
                let (exit, stderr) = match &other {
                    Ok(done) => (
                        done.exit.number(),
                        String::from_utf8_lossy(&done.stderr).trim().to_string(),
                    ),
                    Err(_) => (-1, String::new()),
                };
                diagnostics::record(
                    diagnostics.err,
                    diagnostics.log,
                    &Record {
                        level: Level::Warning,
                        origin: ORIGIN,
                        message: &format!(
                            "git check-ignore failed in {} (exit {exit}): {} candidate(s) left \
                             unfiltered: {stderr}",
                            top.display(),
                            batch.len()
                        ),
                        only_when_switched: false,
                    },
                );
                continue;
            }
        };
        for line in lines(&String::from_utf8_lossy(&finished.stdout)) {
            if line.is_empty() {
                continue;
            }
            if line.starts_with('"') {
                match unquote(line) {
                    Some(bytes) => {
                        dropped.insert(bytes);
                    }
                    None => {
                        let message = format!(
                            "could not decode check-ignore output line {} in {}",
                            repr(line),
                            top.display()
                        );
                        log(diagnostics, Level::Debug, &message);
                    }
                }
            } else {
                dropped.insert(line.as_bytes().to_vec());
            }
        }
    }
    let kept: Vec<PathBuf> = candidates
        .iter()
        .filter(|path| !dropped.contains(absolute(files, path).as_os_str().as_bytes()))
        .cloned()
        .collect();
    let message = format!(
        "{}: dropped {} of {} candidate(s) as gitignored",
        top.display(),
        candidates.len() - kept.len(),
        candidates.len()
    );
    log(diagnostics, Level::Debug, &message);
    kept
}

/// `path` as `git check-ignore` is given it and echoes it: as is when absolute, resolved otherwise.
fn absolute(files: &dyn ReadFiles, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        files.resolve(path)
    }
}

/// The bytes of a C-quoted `line`, as git writes a path: double quotes around it, with the escapes
/// `\a \b \t \n \v \f \r \" \\` and one to three octal digits for a byte. None when it is no such quoting.
fn unquote(line: &str) -> Option<Vec<u8>> {
    let bytes = line.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return None;
    }
    let inner = &bytes[1..bytes.len() - 1];
    let mut out = Vec::with_capacity(inner.len());
    let mut at = 0;
    while at < inner.len() {
        let byte = inner[at];
        at += 1;
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        let escape = *inner.get(at)?;
        at += 1;
        out.push(match escape {
            b'a' => 7,
            b'b' => 8,
            b't' => 9,
            b'n' => 10,
            b'v' => 11,
            b'f' => 12,
            b'r' => 13,
            b'"' => b'"',
            b'\\' => b'\\',
            b'0'..=b'7' => {
                let mut value = u32::from(escape - b'0');
                for _ in 0..2 {
                    match inner.get(at) {
                        Some(digit @ b'0'..=b'7') => {
                            value = value * 8 + u32::from(digit - b'0');
                            at += 1;
                        }
                        _ => break,
                    }
                }
                u8::try_from(value & 0xFF).ok()?
            }
            _ => return None,
        });
    }
    Some(out)
}

/// One `fail` of the check.
fn finding(
    message: String,
    remediation: String,
    file: Option<String>,
    line: Option<i64>,
) -> LintFinding {
    LintFinding {
        source: CORE.to_string(),
        check: EXTRACTABILITY.to_string(),
        status: CheckStatus::Fail,
        message,
        file,
        line,
        remediation: Some(remediation),
    }
}

/// The state of one call of [`extractability`].
struct Run<'a> {
    files: &'a dyn ReadFiles,
    root: &'a Path,
    /// Each manifest read so far, by path.
    manifests: HashMap<PathBuf, Table>,
    /// The findings of manifests read since the last file's findings were taken.
    pending: Vec<LintFinding>,
}

impl Run<'_> {
    /// `path` relative to the root, `/`-joined; as given when it is outside.
    fn rel(&self, path: &Path) -> String {
        let resolved = self.files.resolve(path);
        match resolved.strip_prefix(self.files.resolve(self.root)) {
            Ok(inside) => inside
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/"),
            Err(_) => path.to_string_lossy().into_owned(),
        }
    }

    /// The manifest at `path`, read once: empty when absent, unreadable, or not TOML; empty and noted as a
    /// finding when not UTF-8.
    fn manifest(&mut self, path: &Path) -> &Table {
        if !self.manifests.contains_key(path) {
            let table = self.read_manifest(path);
            self.manifests.insert(path.to_path_buf(), table);
        }
        &self.manifests[path]
    }

    fn read_manifest(&mut self, path: &Path) -> Table {
        let Ok(Some(bytes)) = self.files.read(path) else {
            return Table::new();
        };
        if std::str::from_utf8(&bytes).is_err() {
            let rel = self.rel(path);
            self.pending.push(finding(
                format!("`{rel}` is not UTF-8"),
                format!(
                    "Re-encode `{rel}` as UTF-8; until then its module is named for its directory and \
                     declares nothing in `requires`."
                ),
                None,
                None,
            ));
            return Table::new();
        }
        config_file::parse(path, &bytes).unwrap_or_default()
    }

    /// The module that owns `target` and the directory of its manifest: the nearest `winter-ext.toml` at or
    /// above it, else the workspace at the root.
    fn owner(&mut self, target: &Path) -> (String, PathBuf) {
        let mut dir = if self.files.is_dir(target) {
            target.to_path_buf()
        } else {
            target.parent().map(Path::to_path_buf).unwrap_or_default()
        };
        loop {
            let manifest = dir.join(MANIFEST);
            if self.files.is_file(&manifest) {
                let named = self
                    .manifest(&manifest)
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string);
                let name = named.unwrap_or_else(|| {
                    dir.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default()
                });
                return (name, dir);
            }
            if self.files.resolve(&dir) == self.files.resolve(self.root) {
                break;
            }
            match dir.parent() {
                Some(parent) => dir = parent.to_path_buf(),
                None => break,
            }
        }
        (WORKSPACE.to_string(), self.root.to_path_buf())
    }

    /// What the module owning `dir` declares in `requires`.
    fn requires(&mut self, name: &str, dir: &Path) -> Vec<String> {
        if name == WORKSPACE {
            return Vec::new();
        }
        self.manifest(&dir.join(MANIFEST))
            .get("requires")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|item| !item.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn check_file(
        &mut self,
        file: &Path,
        adjacency: &BTreeMap<&str, &[String]>,
        findings: &mut Vec<LintFinding>,
    ) {
        let (module, module_dir) = self.owner(file);
        let requires = self.requires(&module, &module_dir);
        let Ok(Some(bytes)) = self.files.read(file) else {
            return;
        };
        let text = String::from_utf8_lossy(&bytes);
        let all = lines(&text);
        let exempt = exempt_lines(&all);
        let rel = self.rel(file);
        let mut fenced = false;
        for (index, line) in all.iter().enumerate() {
            let start = strip(line);
            if start.starts_with("```") || start.starts_with("~~~") {
                fenced = !fenced;
                continue;
            }
            if fenced || exempt.contains(&index) {
                continue;
            }
            let mut targets = reference_targets(line);
            for raw in import_paths(line) {
                if let Some(target) = self.import_target(file, &raw, &module_dir) {
                    targets.push(target);
                }
            }
            for target in targets {
                if let Some((message, remediation)) =
                    verdict(&module, &requires, &target, adjacency)
                {
                    let number = i64::try_from(index + 1).unwrap_or(i64::MAX);
                    findings.push(finding(
                        message,
                        remediation,
                        Some(rel.clone()),
                        Some(number),
                    ));
                }
            }
        }
    }

    /// The module an import of `raw` from `file` reaches, or none when it stays inside the owner's directory.
    fn import_target(&mut self, file: &Path, raw: &str, module_dir: &Path) -> Option<String> {
        let base = file.parent().unwrap_or(Path::new(""));
        let resolved = self.files.resolve(&base.join(raw));
        if resolved.starts_with(self.files.resolve(module_dir)) {
            return None;
        }
        Some(self.owner(&resolved).0)
    }
}

/// The indexes of the lines of every block that holds the example marker; a block is a maximal run of lines
/// that are not blank.
fn exempt_lines(all: &[&str]) -> BTreeSet<usize> {
    let mut exempt = BTreeSet::new();
    let mut block: Vec<usize> = Vec::new();
    let mut marked = false;
    for (index, line) in all.iter().enumerate() {
        if strip(line).is_empty() {
            if marked {
                exempt.extend(&block);
            }
            block.clear();
            marked = false;
        } else {
            block.push(index);
            marked |= MARKER.is_match(line).unwrap_or(false);
        }
    }
    if marked {
        exempt.extend(&block);
    }
    exempt
}

/// The modules `scheme:/` references of `line` name, in order, that are a foundation or an extension.
fn reference_targets(line: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for captures in REF.captures_iter(line) {
        let Ok(captures) = captures else {
            break;
        };
        let Some(name) = captures.get(1).map(|name| name.as_str()) else {
            continue;
        };
        if name == WORKSPACE || name == "winter" || name.starts_with("winter-") {
            targets.push(name.to_string());
        }
    }
    targets
}

/// The paths the `@` imports of `line` name, in order, without trailing punctuation and holding a `/` or `.`.
fn import_paths(line: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for captures in IMPORT.captures_iter(line) {
        let Ok(captures) = captures else {
            break;
        };
        let Some(raw) = captures.get(1).map(|raw| raw.as_str()) else {
            continue;
        };
        let raw =
            raw.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}', '>', '"', '\'']);
        if raw.contains('/') || raw.contains('.') {
            paths.push(raw.to_string());
        }
    }
    paths
}

/// The message and remediation for `module` referencing `target`, or none when the reference is allowed.
fn verdict(
    module: &str,
    requires: &[String],
    target: &str,
    adjacency: &BTreeMap<&str, &[String]>,
) -> Option<(String, String)> {
    let is_core = |name: &str| CORE_MODULES.contains(&name);
    if target == module || (is_core(module) && is_core(target)) {
        return None;
    }
    if is_core(module) {
        return Some((
            format!("core module `{module}` references extension `{target}` (layering violation)"),
            "A foundation must not depend on an extension. Drop the reference, move the content into core, \
             or mark it `<!-- winter-lint:example -->` if purely illustrative."
                .to_string(),
        ));
    }
    if is_core(target) || requires.iter().any(|required| required == target) {
        return None;
    }
    if adjacency.contains_key(target) {
        return Some((
            format!("`{module}` references `{target}` but does not declare it in `requires`"),
            format!(
                "Add `{target}` to {module}'s winter-ext.toml `requires`, or mark the reference \
                 `<!-- winter-lint:example -->` if it is only an illustration."
            ),
        ));
    }
    Some((
        format!("`{module}` references unknown / uninstalled module `{target}`"),
        format!(
            "Declare `{target}` in `requires` if it is a real dependency, or mark the reference \
             `<!-- winter-lint:example -->` if it is only an illustration."
        ),
    ))
}

/// The `requires` cycles of `adjacency`: depth-first over its keys in order, each cycle as the path from the
/// node met again back to it, kept when its node set is new.
fn cycles(adjacency: &BTreeMap<&str, &[String]>) -> Vec<Vec<String>> {
    struct Walk<'a, 'm> {
        adjacency: &'m BTreeMap<&'a str, &'a [String]>,
        finished: BTreeSet<&'m str>,
        path: Vec<&'m str>,
        seen: BTreeSet<BTreeSet<&'m str>>,
        found: Vec<Vec<String>>,
    }

    impl<'m> Walk<'_, 'm> {
        fn visit(&mut self, node: &'m str) {
            self.path.push(node);
            let requires: &'m [String] = self.adjacency.get(node).copied().unwrap_or(&[]);
            for target in requires {
                let target: &'m str = target;
                if !self.adjacency.contains_key(target) {
                    continue;
                }
                if let Some(at) = self.path.iter().position(|step| *step == target) {
                    let mut cycle: Vec<&str> = self.path[at..].to_vec();
                    let members: BTreeSet<&str> = cycle.iter().copied().collect();
                    cycle.push(target);
                    if self.seen.insert(members) {
                        self.found
                            .push(cycle.into_iter().map(str::to_string).collect());
                    }
                } else if !self.finished.contains(target) {
                    self.visit(target);
                }
            }
            self.path.pop();
            self.finished.insert(node);
        }
    }

    let mut walk = Walk {
        adjacency,
        finished: BTreeSet::new(),
        path: Vec::new(),
        seen: BTreeSet::new(),
        found: Vec::new(),
    };
    for node in adjacency.keys().copied() {
        if !walk.finished.contains(node) {
            walk.visit(node);
        }
    }
    walk.found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::MemoryFiles;

    #[test]
    fn effective_bytes_collapses_white_space_and_rule_runs() {
        assert_eq!(effective_bytes("a  \n\t b"), 3);
        assert_eq!(effective_bytes("====="), 3);
        assert_eq!(effective_bytes("aaaaa"), 5);
        assert_eq!(effective_bytes("é"), 2);
        assert_eq!(effective_bytes("a\u{1c}b"), 3);
        assert_eq!(effective_bytes(""), 0);
    }

    #[test]
    fn unquote_decodes_what_git_quotes_and_refuses_the_rest() {
        assert_eq!(
            unquote(r#""a\303\251.md""#),
            Some("aé.md".as_bytes().to_vec())
        );
        assert_eq!(unquote(r#""a\tb""#), Some(b"a\tb".to_vec()));
        for bad in [r#""a\qb""#, r#""a\""#, r#""x"#, r#"""#] {
            assert_eq!(unquote(bad), None, "{bad}");
        }
    }

    fn map<'a>(entries: &'a [(&'a str, Vec<String>)]) -> BTreeMap<&'a str, &'a [String]> {
        entries
            .iter()
            .map(|(name, requires)| (*name, requires.as_slice()))
            .collect()
    }

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    fn known() -> Vec<(&'static str, Vec<String>)> {
        ["winter-a", "winter-b", "winter-c"]
            .into_iter()
            .map(|name| (name, Vec::new()))
            .collect()
    }

    fn judged(module: &str, requires: &[&str], target: &str) -> Option<(String, String)> {
        let entries = known();
        verdict(module, &names(requires), target, &map(&entries))
    }

    #[test]
    fn a_modules_own_target_core_to_core_and_extension_to_core_give_nothing() {
        assert_eq!(judged("winter-a", &[], "winter-a"), None);
        for core in ["winter", "winter-cli", "workspace"] {
            assert_eq!(judged("winter-a", &[], core), None);
            assert_eq!(judged("workspace", &[], core), None);
        }
    }

    #[test]
    fn a_core_module_referencing_an_extension_is_a_layering_violation() {
        assert_eq!(
            judged("workspace", &[], "winter-c"),
            Some((
                "core module `workspace` references extension `winter-c` (layering violation)"
                    .to_string(),
                "A foundation must not depend on an extension. Drop the reference, move the content \
                 into core, or mark it `<!-- winter-lint:example -->` if purely illustrative."
                    .to_string()
            ))
        );
    }

    #[test]
    fn a_declared_target_gives_nothing_known_or_not() {
        assert_eq!(judged("winter-a", &["winter-b"], "winter-b"), None);
        assert_eq!(judged("winter-a", &["winter-ghost"], "winter-ghost"), None);
    }

    #[test]
    fn a_known_undeclared_target_asks_for_a_requires_entry() {
        assert_eq!(
            judged("winter-a", &[], "winter-c"),
            Some((
                "`winter-a` references `winter-c` but does not declare it in `requires`"
                    .to_string(),
                "Add `winter-c` to winter-a's winter-ext.toml `requires`, or mark the reference \
                 `<!-- winter-lint:example -->` if it is only an illustration."
                    .to_string()
            ))
        );
    }

    #[test]
    fn any_other_target_is_unknown() {
        assert_eq!(
            judged("winter-a", &[], "winter-z"),
            Some((
                "`winter-a` references unknown / uninstalled module `winter-z`".to_string(),
                "Declare `winter-z` in `requires` if it is a real dependency, or mark the reference \
                 `<!-- winter-lint:example -->` if it is only an illustration."
                    .to_string()
            ))
        );
    }

    #[test]
    fn ref_keeps_foundation_and_winter_names_and_drops_the_rest() {
        assert_eq!(reference_targets("see `winter-c:/x`"), ["winter-c"]);
        assert_eq!(
            reference_targets(
                "winter-context:/python/x.md and workspace:/context/y.md and winter:/z"
            ),
            ["winter-context", "workspace", "winter"]
        );
        assert!(reference_targets("a https://example.com and file:/tmp/x and foo:/x").is_empty());
        assert!(reference_targets("a.winter-c:/x and x-winter-c:/y and a/winter-c:/z").is_empty());
    }

    #[test]
    fn import_trims_trailing_punctuation_and_drops_a_target_without_a_slash_or_dot() {
        assert_eq!(import_paths("@context/x.md"), ["context/x.md"]);
        assert_eq!(
            import_paths("IMPORTANT: this declares pieces in @context/x.md that matter."),
            ["context/x.md"]
        );
        assert_eq!(import_paths("see @../sib/y.md."), ["../sib/y.md"]);
        assert_eq!(import_paths("see (@context/x.md)"), ["context/x.md"]);
        assert_eq!(import_paths("[link](@context/x.md)"), ["context/x.md"]);
        assert_eq!(import_paths("read \"@context/x.md\"."), ["context/x.md"]);
        assert_eq!(
            import_paths("read @a/b.md and also @c/d.md"),
            ["a/b.md", "c/d.md"]
        );
        assert_eq!(import_paths("@x/y.md.,;:!?)]}>\"'"), ["x/y.md"]);
        assert!(import_paths("@param foo").is_empty());
        assert!(import_paths("ping user@example.com for help").is_empty());
    }

    #[test]
    fn marker_matches_with_or_without_spacing_and_in_any_case() {
        assert!(MARKER.is_match("<!--winter-lint:EXAMPLE-->").unwrap());
        assert!(MARKER.is_match("<!--  winter-lint:  example  -->").unwrap());
        assert!(
            MARKER
                .is_match("x winter-x:/y <!-- winter-lint:example -->")
                .unwrap()
        );
        assert!(!MARKER.is_match("<!-- winter-lint:other -->").unwrap());
    }

    #[test]
    fn a_marker_exempts_its_whole_block() {
        let wrapped = [
            "see winter-x:/y for the",
            "notation. <!-- winter-lint:example -->",
            "",
            "winter-x:/z.md",
        ];
        assert_eq!(exempt_lines(&wrapped), BTreeSet::from([0, 1]));
    }

    #[test]
    fn a_marker_alone_in_a_block_exempts_only_itself() {
        let lines = ["<!-- winter-lint:example -->", "", "| a | b |"];
        assert_eq!(exempt_lines(&lines), BTreeSet::from([0]));
    }

    fn cycle_texts(entries: &[(&str, Vec<String>)]) -> Vec<String> {
        cycles(&map(entries))
            .into_iter()
            .map(|cycle| cycle.join(" → "))
            .collect()
    }

    #[test]
    fn cycles_are_reported_in_depth_first_order() {
        let entries = [
            ("winter-a", names(&["winter-b"])),
            ("winter-b", names(&["winter-a"])),
            ("winter-c", names(&["winter-c", "winter-q"])),
        ];
        assert_eq!(
            cycle_texts(&entries),
            ["winter-a → winter-b → winter-a", "winter-c → winter-c"]
        );
    }

    #[test]
    fn cycle_findings_carry_the_fixed_message_and_remediation() {
        let entries = [
            ("winter-a", names(&["winter-b"])),
            ("winter-b", names(&["winter-a"])),
        ];
        let map = map(&entries);
        let findings = extractability(&MemoryFiles::default(), Path::new("/ws"), &map, &[]);
        assert_eq!(
            findings,
            [LintFinding {
                source: "core".into(),
                check: "extractability".into(),
                status: CheckStatus::Fail,
                message: "dependency cycle in `requires`: winter-a → winter-b → winter-a".into(),
                file: None,
                line: None,
                remediation: Some(
                    "Break the cycle — a module's requires graph must be acyclic.".into()
                ),
            }]
        );
    }

    #[test]
    fn an_acyclic_map_and_edges_to_unknown_nodes_give_no_cycle() {
        assert!(cycle_texts(&[("a", names(&["b"])), ("b", Vec::new())]).is_empty());
        assert!(cycle_texts(&[("a", names(&["ghost"]))]).is_empty());
        let one = [("a", names(&["b"])), ("b", names(&["a"]))];
        assert_eq!(cycle_texts(&one).len(), 1);
    }

    fn import_module(files: &MemoryFiles, raw: &str) -> Option<String> {
        let mut run = Run {
            files,
            root: Path::new("/ws"),
            manifests: HashMap::new(),
            pending: Vec::new(),
        };
        run.import_target(Path::new("/ws/modA/CLAUDE.md"), raw, Path::new("/ws/modA"))
    }

    fn two_modules() -> MemoryFiles {
        MemoryFiles::default()
            .with("/ws/modA/winter-ext.toml", b"name = \"winter-a\"\n")
            .with("/ws/modA/CLAUDE.md", b"")
            .with("/ws/modB/winter-ext.toml", b"name = \"winter-b\"\n")
            .with("/ws/modB/thing.md", b"")
    }

    #[test]
    fn an_import_inside_the_owner_is_dropped() {
        assert_eq!(import_module(&two_modules(), "sub/thing.md"), None);
    }

    #[test]
    fn an_import_into_a_sibling_module_names_that_module() {
        assert_eq!(
            import_module(&two_modules(), "../modB/thing.md").as_deref(),
            Some("winter-b")
        );
    }

    #[test]
    fn an_absolute_import_replaces_the_parent() {
        assert_eq!(
            import_module(&two_modules(), "/ws/modB/thing.md").as_deref(),
            Some("winter-b")
        );
    }

    #[test]
    fn a_manifest_without_a_name_names_the_module_for_its_directory() {
        let files = MemoryFiles::default()
            .with("/ws/modX/winter-ext.toml", b"requires = []\n")
            .with("/ws/modX/a.md", b"");
        let mut run = Run {
            files: &files,
            root: Path::new("/ws"),
            manifests: HashMap::new(),
            pending: Vec::new(),
        };
        assert_eq!(run.owner(Path::new("/ws/modX/a.md")).0, "modX");
        assert_eq!(run.owner(Path::new("/ws/other/a.md")).0, "workspace");
    }

    #[test]
    fn requires_keeps_the_non_empty_strings_of_an_array() {
        let files = MemoryFiles::default().with(
            "/ws/m/winter-ext.toml",
            b"name = \"winter-m\"\nrequires = [\"winter-a\", \"\", 3, \"winter-b\"]\n",
        );
        let mut run = Run {
            files: &files,
            root: Path::new("/ws"),
            manifests: HashMap::new(),
            pending: Vec::new(),
        };
        assert_eq!(
            run.requires("winter-m", Path::new("/ws/m")),
            ["winter-a", "winter-b"]
        );
        assert!(run.requires("workspace", Path::new("/ws")).is_empty());
    }

    #[test]
    fn an_unparseable_or_absent_manifest_is_empty_and_silent() {
        let files = MemoryFiles::default().with("/ws/m/winter-ext.toml", b"= nonsense");
        let mut run = Run {
            files: &files,
            root: Path::new("/ws"),
            manifests: HashMap::new(),
            pending: Vec::new(),
        };
        assert!(run.manifest(Path::new("/ws/m/winter-ext.toml")).is_empty());
        assert!(
            run.manifest(Path::new("/ws/none/winter-ext.toml"))
                .is_empty()
        );
        assert!(run.pending.is_empty());
    }

    #[test]
    fn the_walk_lists_files_first_then_subdirectories_and_skips_pruned_and_linked_ones() {
        let files = MemoryFiles::default()
            .with("/t/a.md", b"")
            .with("/t/b.txt", b"")
            .with("/t/sub/c.md", b"")
            .with("/t/node_modules/d.md", b"")
            .with("/t/.git/e.md", b"")
            .with("/real/f.md", b"")
            .link("/t/linked", "/real")
            .link("/t/dangling.md", "/nowhere");
        let walked = walk(&files, Path::new("/t"));
        let walked: Vec<_> = walked.iter().map(|path| path.to_str().unwrap()).collect();
        assert_eq!(walked.len(), 3, "{walked:?}");
        assert!(walked[..2].contains(&"/t/a.md"));
        assert!(walked[..2].contains(&"/t/dangling.md"));
        assert_eq!(walked[2], "/t/sub/c.md");
        assert!(walk(&files, Path::new("/t/missing")).is_empty());
    }

    #[test]
    fn a_fence_and_a_marked_block_are_skipped_and_the_rest_is_judged() {
        let text = "winter-b:/x.md\n\n```\nwinter-c:/f.md\n```\n\nwinter-c:/e.md <!-- winter-lint:example -->\n\nwinter-c:/z.md\n";
        let files = MemoryFiles::default()
            .with("/ws/mod-a/winter-ext.toml", b"name = \"winter-a\"\n")
            .with("/ws/mod-a/guide.md", text.as_bytes());
        let entries = [
            ("winter-a", Vec::new()),
            ("winter-b", Vec::new()),
            ("winter-c", Vec::new()),
        ];
        let findings = extractability(
            &files,
            Path::new("/ws"),
            &map(&entries),
            &[PathBuf::from("/ws")],
        );
        let at: Vec<_> = findings
            .iter()
            .map(|f| (f.file.clone().unwrap(), f.line.unwrap()))
            .collect();
        assert_eq!(
            at,
            [
                ("mod-a/guide.md".to_string(), 1),
                ("mod-a/guide.md".to_string(), 9)
            ]
        );
    }

    #[test]
    fn a_non_utf8_manifest_is_one_file_less_fail_after_its_first_files_findings() {
        let files = MemoryFiles::default()
            .with("/ws/m/winter-ext.toml", &[0xff, 0xfe])
            .with("/ws/m/a.md", b"winter-z:/q.md\n")
            .with("/ws/m/b.md", b"winter-z:/q.md\n");
        let entries: [(&str, Vec<String>); 0] = [];
        let findings = extractability(
            &files,
            Path::new("/ws"),
            &map(&entries),
            &[PathBuf::from("/ws")],
        );
        assert_eq!(findings.len(), 3);
        assert_eq!(findings[0].file.as_deref(), Some("m/a.md"));
        assert_eq!(
            findings[0].message,
            "`m` references unknown / uninstalled module `winter-z`"
        );
        assert_eq!(findings[1].message, "`m/winter-ext.toml` is not UTF-8");
        assert_eq!((findings[1].file.clone(), findings[1].line), (None, None));
        assert_eq!(
            findings[1].remediation.as_deref(),
            Some(
                "Re-encode `m/winter-ext.toml` as UTF-8; until then its module is named for its directory and declares nothing in `requires`."
            )
        );
        assert_eq!(findings[2].file.as_deref(), Some("m/b.md"));
    }
}
