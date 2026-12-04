//! The doctor probe runners: the workspace's own `doctor`, and each adopted extension's.
//!
//! Each runner starts the probe of its seam row through the program port's `run`, with no deadline and no output
//! limit, and turns every outcome into [`ProbeResult`]s: what the probe wrote, a refusal of the preflight, a start
//! failure, and a manifest that does not load. One probe's failure never hides another's results.

use std::path::Path;

use super::{CheckStatus, PROTOCOL_NAME, ProbeResult, parse_probe_output};
use crate::config_model::Workspace;
use crate::extensions::{self, Contribution, Extension, ExtensionSet};
use crate::ports::Ports;
use crate::scripts::{self, Refusal, Row, ScriptCall};

/// The source of the workspace's own probe results.
const PROJECT: &str = "project";

/// The name of the result that reports a manifest which does not load.
const MANIFEST: &str = "manifest";

/// The results of the workspace's `doctor` probe; none when the key is absent or empty.
pub fn run_workspace_probe(ports: &Ports<'_>, workspace: &Workspace) -> Vec<ProbeResult> {
    let Some(declared) = workspace
        .config
        .doctor
        .as_deref()
        .filter(|declared| !declared.is_empty())
    else {
        return Vec::new();
    };
    probe(ports, workspace, &workspace.root, PROJECT, declared, |_| {
        Row::WorkspaceProbe
    })
}

/// The results of each adopted extension's `doctor` probe, in the order of `set.extensions`.
///
/// A member is probed only when `extensions::adopts` lets it contribute `Doctor`, which needs its manifest file.
/// A manifest that does not load is one `fail` named `manifest` under the extension's name, and a manifest that
/// declares no `doctor` adds nothing.
pub fn run_extension_probes(
    ports: &Ports<'_>,
    workspace: &Workspace,
    set: &ExtensionSet,
) -> Vec<ProbeResult> {
    let mode = workspace.config.adopt_extensions;
    let mut results = Vec::new();
    for extension in &set.extensions {
        if !extensions::adopts(mode, extension, Contribution::Doctor) {
            continue;
        }
        results.extend(extension_probe(ports, workspace, extension));
    }
    results
}

fn extension_probe(
    ports: &Ports<'_>,
    workspace: &Workspace,
    extension: &Extension,
) -> Vec<ProbeResult> {
    let manifest = match extensions::load_manifest(ports.files, extension, extension.manifest) {
        Ok(manifest) => manifest,
        Err(error) => {
            return vec![fail(&extension.name, MANIFEST, error.to_string(), None)];
        }
    };
    let Some(declared) = manifest.doctor.as_deref() else {
        return Vec::new();
    };
    let config_dir = ports.files.resolve(&extension.config_dir);
    probe(
        ports,
        workspace,
        &extension.source,
        &manifest.prefix,
        declared,
        |prefix| Row::ExtensionProbe {
            extension: scripts::Extension {
                source: &extension.source,
                prefix,
                config_dir: &config_dir,
                service_prefix: &workspace.config.service_prefix,
            },
        },
    )
}

/// Preflights `declared` against `directory`, then runs it in the workspace root with the row `row` builds from
/// `source`, and reads back its results under `source`.
fn probe<'a>(
    ports: &Ports<'_>,
    workspace: &Workspace,
    directory: &Path,
    source: &'a str,
    declared: &str,
    row: impl FnOnce(&'a str) -> Row<'a>,
) -> Vec<ProbeResult> {
    let script = match scripts::preflight(ports.files, directory, declared) {
        Ok(script) => script,
        Err(refusal) => return vec![refused(source, refusal)],
    };
    let call = ScriptCall::new(row(source), &workspace.root, &script, ports.tracer);
    match call.lend(|call| ports.programs.run(call)) {
        Ok(finished) => parse_probe_output(
            source,
            &String::from_utf8_lossy(&finished.stdout),
            &String::from_utf8_lossy(&finished.stderr),
            finished.exit.number(),
        ),
        Err(error) => vec![fail(
            source,
            PROTOCOL_NAME,
            format!("the doctor probe could not be started: {error}"),
            None,
        )],
    }
}

/// The one `fail` of a probe the preflight refused; only a script that is not executable has a remediation.
fn refused(source: &str, refusal: Refusal) -> ProbeResult {
    let (message, remediation) = match refusal {
        Refusal::Escaping(path) => (
            format!(
                "the doctor probe {} resolves outside its declaring directory",
                path.display()
            ),
            None,
        ),
        Refusal::Missing(path) => (
            format!("the doctor probe was not found at {}", path.display()),
            None,
        ),
        Refusal::NotExecutable(path) => (
            format!("the doctor probe {} is not executable", path.display()),
            Some(format!(
                "make it executable with `chmod +x {}`",
                path.display()
            )),
        ),
    };
    fail(source, PROTOCOL_NAME, message, remediation)
}

fn fail(source: &str, name: &str, message: String, remediation: Option<String>) -> ProbeResult {
    ProbeResult {
        source: source.to_owned(),
        name: name.to_owned(),
        status: CheckStatus::Fail,
        message,
        remediation,
    }
}
