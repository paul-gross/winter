//! The lint runners: the workspace's own `lint` scripts, and each adopted extension's.
//!
//! Each runner starts every declared script of its seam row in order through the program port's `run`, with no
//! deadline and no output limit, and turns every outcome into [`LintFinding`]s: what the script wrote, a refusal of
//! the preflight, a failed run, and a manifest that does not load. One script's or extension's failure never stops a
//! later one.

use std::path::Path;

use super::{
    CheckStatus, LintCheckOutcome, LintFinding, LintScope, lint_violation, parse_lint_output,
};
use crate::config_model::Workspace;
use crate::extensions::{self, Contribution, Extension, ExtensionSet};
use crate::ports::Ports;
use crate::scripts::{self, Refusal, Row, ScriptCall};

/// The source of the workspace's own findings.
const WORKSPACE_SOURCE: &str = "project";

/// The check a finding carries when an extension's manifest failed to load.
const MANIFEST_CHECK: &str = "manifest";

/// The workspace's own lint scripts run once each against `scope`, in declared order: `None` when it declares none,
/// else one outcome with source `project`. A script that may not or cannot start is its one `fail`, and the later
/// scripts still run.
pub fn run_workspace_lint(
    ports: &Ports<'_>,
    workspace: &Workspace,
    cli: &Path,
    scope: &LintScope,
) -> Option<LintCheckOutcome> {
    let scripts = &workspace.config.lint_scripts;
    if scripts.is_empty() {
        return None;
    }
    let lint = lint_row(cli, scope);
    let findings = scripts
        .iter()
        .flat_map(|declared| {
            run_lint_script(
                ports,
                workspace,
                WORKSPACE_SOURCE,
                &workspace.root,
                "workspace",
                declared,
                Row::WorkspaceLint { lint },
            )
        })
        .collect();
    Some(LintCheckOutcome {
        source: WORKSPACE_SOURCE.to_owned(),
        findings,
    })
}

/// Each adopted member of `set.extensions` with a manifest file, in order, runs its manifest's lint scripts once
/// each against `scope`. A manifest that fails to load is one outcome with source the extension's name, a manifest
/// declaring no lint script adds none, and any other member adds one outcome with source its resolved prefix. A
/// failing script or extension never stops a later one.
pub fn run_extension_lint(
    ports: &Ports<'_>,
    workspace: &Workspace,
    set: &ExtensionSet,
    cli: &Path,
    scope: &LintScope,
) -> Vec<LintCheckOutcome> {
    let mode = workspace.config.adopt_extensions;
    set.extensions
        .iter()
        .filter(|extension| extensions::adopts(mode, extension, Contribution::Lint))
        .filter_map(|extension| extension_lint(ports, workspace, extension, cli, scope))
        .collect()
}

fn extension_lint(
    ports: &Ports<'_>,
    workspace: &Workspace,
    extension: &Extension,
    cli: &Path,
    scope: &LintScope,
) -> Option<LintCheckOutcome> {
    let manifest = match extensions::load_manifest(ports.files, extension, extension.manifest) {
        Ok(manifest) => manifest,
        Err(error) => {
            return Some(LintCheckOutcome {
                source: extension.name.clone(),
                findings: vec![LintFinding {
                    source: extension.name.clone(),
                    check: MANIFEST_CHECK.to_owned(),
                    status: CheckStatus::Fail,
                    message: error.to_string(),
                    file: None,
                    line: None,
                    remediation: None,
                }],
            });
        }
    };
    if manifest.lint.is_empty() {
        return None;
    }
    let config_dir = ports.files.resolve(&extension.config_dir);
    let row = Row::ExtensionLint {
        extension: scripts::Extension {
            source: &extension.source,
            prefix: &manifest.prefix,
            config_dir: &config_dir,
            service_prefix: &workspace.config.service_prefix,
        },
        lint: lint_row(cli, scope),
    };
    let findings = manifest
        .lint
        .iter()
        .flat_map(|declared| {
            run_lint_script(
                ports,
                workspace,
                &manifest.prefix,
                &extension.source,
                "extension",
                declared,
                row,
            )
        })
        .collect();
    Some(LintCheckOutcome {
        source: manifest.prefix.clone(),
        findings,
    })
}

fn lint_row<'a>(cli: &'a Path, scope: &'a LintScope) -> scripts::Lint<'a> {
    scripts::Lint {
        cli,
        scope: scope.kind.word(),
        paths: &scope.paths,
    }
}

/// The findings of the script `declared` in `directory`, run captured with `row`'s call, or the one `fail` of the
/// refusal that kept it from starting, or of the port error that ended its run. The port answers one error for a
/// failed start and for a failed read or wait alike, so the message names both. `owner` names the directory in an
/// escape's message.
fn run_lint_script(
    ports: &Ports<'_>,
    workspace: &Workspace,
    source: &str,
    directory: &Path,
    owner: &str,
    declared: &str,
    row: Row<'_>,
) -> Vec<LintFinding> {
    let script = match scripts::preflight(ports.files, directory, declared) {
        Ok(script) => script,
        Err(refusal) => return vec![refused(source, owner, declared, refusal)],
    };
    let call = ScriptCall::new(row, &workspace.root, &script, ports.tracer);
    match call.lend(|call| ports.programs.run(call)) {
        Ok(finished) => parse_lint_output(
            source,
            &String::from_utf8_lossy(&finished.stdout),
            &String::from_utf8_lossy(&finished.stderr),
            finished.exit.number(),
        ),
        Err(error) => vec![lint_failure(
            source,
            format!(
                "lint script {} could not be started or did not run to completion: {error}",
                script.display()
            ),
            None,
        )],
    }
}

/// The one `fail` of a script `refusal` kept from running.
fn refused(source: &str, owner: &str, declared: &str, refusal: Refusal) -> LintFinding {
    match refusal {
        Refusal::Escaping(_) => lint_failure(
            source,
            format!("lint path `{declared}` escapes the {owner} directory"),
            None,
        ),
        Refusal::Missing(path) => lint_failure(
            source,
            format!("lint script not found at {}", path.display()),
            None,
        ),
        Refusal::NotExecutable(path) => lint_failure(
            source,
            format!("lint script not executable: {}", path.display()),
            Some(format!("chmod +x {}", path.display())),
        ),
    }
}

fn lint_failure(source: &str, message: String, remediation: Option<String>) -> LintFinding {
    LintFinding {
        remediation,
        ..lint_violation(source, CheckStatus::Fail, message)
    }
}
