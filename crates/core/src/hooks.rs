//! Sequential lifecycle hook dispatch over a fresh extension snapshot.

use crate::config_model::{AdoptExtensions, Workspace};
use crate::extensions::{self, Contribution};
use crate::init_events::{Action, Emit, InitEvent};
use crate::ports::Ports;
use crate::process::ProcessEnv;
use crate::programs::StreamError;
use crate::scripts::{self, Row, ScriptCall};
use crate::termination::{HookError, RepoMessage, Termination};

/// The manifest key of a lifecycle hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    OnEnvInit,
    OnEnvDestroy,
    OnWorkspaceReconcile,
}

impl Phase {
    /// The key used by the manifest and the phase detail of events.
    pub fn name(self) -> &'static str {
        match self {
            Self::OnEnvInit => "on_env_init",
            Self::OnEnvDestroy => "on_env_destroy",
            Self::OnWorkspaceReconcile => "on_workspace_reconcile",
        }
    }
}

/// Where a hook runs, with the environment index already supplied by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope<'a> {
    Workspace,
    Env { name: &'a str, index: i64 },
}

/// Runs each adopted hook once. A hook failure does not stop siblings; a sink refusal does.
///
/// The supplied program port already owns the invocation's environment snapshot. Script rows only
/// overlay their declared variables; dispatch does not rebuild or scrub that snapshot.
pub fn dispatch(
    ports: &Ports<'_>,
    _env: &ProcessEnv,
    workspace: &Workspace,
    phase: Phase,
    scope: Scope<'_>,
    emit: &mut Emit<'_>,
) -> Result<bool, Termination> {
    let mode = workspace.config.adopt_extensions;
    if mode == AdoptExtensions::None {
        return Ok(true);
    }
    let set = extensions::resolve(ports.files, workspace);
    let mut success = true;
    for extension in &set.extensions {
        if !ports.files.is_dir(&extension.source)
            || !extensions::adopts(mode, extension, Contribution::Hooks)
        {
            continue;
        }
        let result = run(ports, workspace, extension, phase, scope, emit)?;
        if let Err(error) = result {
            success = false;
            emit(InitEvent::RepoError {
                repo: extension.name.clone(),
                error: RepoMessage::Hook(error).to_string(),
            })?;
        }
    }
    Ok(success)
}

fn run(
    ports: &Ports<'_>,
    workspace: &Workspace,
    extension: &extensions::Extension,
    phase: Phase,
    scope: Scope<'_>,
    emit: &mut Emit<'_>,
) -> Result<Result<(), HookError>, Termination> {
    let manifest = match extensions::load_manifest(ports.files, extension, extension.manifest) {
        Ok(manifest) => manifest,
        Err(error) => return Ok(Err(HookError::Manifest(error))),
    };
    // Old providers wrapped compose/tmux teardown here, bypassing built-in safeguards.
    if phase == Phase::OnEnvDestroy && manifest.legacy_service_registration {
        return Ok(Ok(()));
    }
    let name = phase.name();
    let Some((_, declared)) = manifest.hooks.iter().find(|(key, _)| key == name) else {
        return Ok(Ok(()));
    };
    if declared.is_empty() {
        return Ok(Ok(()));
    }
    let script = match scripts::preflight(ports.files, &extension.source, declared) {
        Ok(script) => script,
        Err(refusal) => {
            let hook = name.to_owned();
            return Ok(Err(match refusal {
                scripts::Refusal::Escaping(_) => HookError::EscapesExtension { hook },
                scripts::Refusal::Missing(path) => HookError::NotFound { hook, path },
                scripts::Refusal::NotExecutable(_) => HookError::NotExecutable { hook },
            }));
        }
    };
    let config_dir = ports.files.resolve(&extension.config_dir);
    let script_extension = scripts::Extension {
        source: &extension.source,
        prefix: &manifest.prefix,
        config_dir: &config_dir,
        service_prefix: &workspace.config.service_prefix,
    };
    let row = match scope {
        Scope::Workspace => Row::WorkspaceHook {
            extension: script_extension,
            ports: &workspace.config.ports,
        },
        Scope::Env { name, index } => Row::EnvHook {
            extension: script_extension,
            ports: &workspace.config.ports,
            env: name,
            index,
        },
    };
    let call = ScriptCall::new(row, &workspace.root, &script, ports.tracer);
    let command = format!("hook {name}");
    emit(InitEvent::CmdStarted {
        repo: extension.name.clone(),
        command: command.clone(),
    })?;
    let mut stopped = None;
    let exit = call.lend(|call| {
        ports.programs.stream(call, &mut |line| {
            if stopped.is_none() {
                stopped = emit(InitEvent::CmdOutputLine {
                    repo: extension.name.clone(),
                    line: String::from_utf8_lossy(line).into_owned(),
                })
                .err();
            }
        })
    });
    // The port drains and reaps the child even after the sink refuses. Its first ending wins.
    if let Some(ending) = stopped {
        return Err(ending);
    }
    let code = match exit {
        Ok(exit) => exit.number(),
        Err(error) => {
            let name = name.to_owned();
            return Ok(Err(match error {
                StreamError::Start(error) => HookError::Spawn {
                    name,
                    cause: error.to_string(),
                },
                StreamError::Read(error) => HookError::Read {
                    name,
                    cause: error.to_string(),
                },
            }));
        }
    };
    emit(InitEvent::CmdCompleted {
        repo: extension.name.clone(),
        command,
        returncode: code,
    })?;
    if code != 0 {
        return Ok(Err(HookError::Exit {
            name: name.to_owned(),
            code,
        }));
    }
    emit(InitEvent::RepoAction {
        repo: extension.name.clone(),
        location: call.cwd().display().to_string(),
        action: Action::HookRan,
        detail: name.to_owned(),
    })?;
    Ok(Ok(()))
}
