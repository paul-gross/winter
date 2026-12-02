//! The call of a declared script: the hook, the doctor probe, and the lint check, one row each as the seams of
//! the invocation contract list them.
//!
//! A row is given every value its environment holds, and the module reads no file, no configuration, and no
//! extension set. It builds the call and starts nothing; the runners that start and read one back take it from
//! here.
//!
//! It also decides whether a declared script may start: the script lies inside its declaring directory, it is a
//! regular file, and the invoking user may execute it, the first failed check being the answer.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use crate::config_model::Ports;
use crate::files::ReadFiles;
use crate::programs::{Call, Group, Program, Stdin};
use crate::trace::{CommandTracer, lay_context};

/// The extension a script row belongs to, as the base five of its environment name it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Extension<'a> {
    /// The extension's source: `WINTER_EXT_DIR`.
    pub source: &'a Path,
    /// The resolved prefix: `WINTER_EXT_PREFIX`.
    pub prefix: &'a str,
    /// The writable asset location, as the caller resolved it, which need not exist: `WINTER_EXT_CONFIG_DIR`.
    pub config_dir: &'a Path,
    /// The `service_prefix` key: `WINTER_SERVICE_PREFIX`.
    pub service_prefix: &'a str,
}

/// What a lint check is told of its scope.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Lint<'a> {
    /// The binary's own resolved executable path: `WINTER_CLI`.
    pub cli: &'a Path,
    /// The word of the scope: `all`, `repo`, `env`, or `changed`.
    pub scope: &'a str,
    /// The absolute paths of the scope, which `WINTER_LINT_PATHS` joins by newlines.
    pub paths: &'a [PathBuf],
}

/// The six script rows of the seams table.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Row<'a> {
    /// `on_env_init` and `on_env_destroy`, run in the directory of the environment.
    EnvHook {
        extension: Extension<'a>,
        ports: &'a Ports,
        env: &'a str,
        index: i64,
    },
    /// `on_workspace_reconcile`.
    WorkspaceHook {
        extension: Extension<'a>,
        ports: &'a Ports,
    },
    /// The `doctor` probe of a manifest.
    #[allow(dead_code, reason = "the check runners consume this shared seam")]
    ExtensionProbe { extension: Extension<'a> },
    /// The `doctor` probe of the workspace.
    #[allow(dead_code, reason = "the check runners consume this shared seam")]
    WorkspaceProbe,
    /// The `lint` check of a manifest.
    #[allow(dead_code, reason = "the check runners consume this shared seam")]
    ExtensionLint {
        extension: Extension<'a>,
        lint: Lint<'a>,
    },
    /// The `lint` check of the workspace.
    #[allow(dead_code, reason = "the check runners consume this shared seam")]
    WorkspaceLint { lint: Lint<'a> },
}

/// A script call that owns its values and lends the [`Call`] of the program port.
#[derive(Debug)]
pub(crate) struct ScriptCall {
    script: PathBuf,
    cwd: PathBuf,
    env: Vec<(OsString, OsString)>,
    remove: Vec<OsString>,
}

impl ScriptCall {
    /// The call of `script` for `row` in the workspace at `root`. The trace context is the command span's.
    pub(crate) fn new(
        row: Row<'_>,
        root: &Path,
        script: &Path,
        tracer: &dyn CommandTracer,
    ) -> Self {
        let mut env: Vec<(OsString, OsString)> = Vec::new();
        let mut remove = Vec::new();
        let mut cwd = root.to_owned();
        env.push(("WINTER_WORKSPACE_DIR".into(), root.into()));
        match row {
            Row::EnvHook {
                extension,
                ports,
                env: name,
                index,
            } => {
                cwd = root.join(name);
                extension_names(&mut env, extension);
                env.push(port_base_name("WINTER_WORKSPACE_PORT_BASE", ports, 0));
                env.push(("WINTER_ENV".into(), name.into()));
                env.push(("WINTER_ENV_INDEX".into(), index.to_string().into()));
                env.push(port_base_name("WINTER_PORT_BASE", ports, index));
            }
            Row::WorkspaceHook { extension, ports } => {
                extension_names(&mut env, extension);
                env.push(port_base_name("WINTER_WORKSPACE_PORT_BASE", ports, 0));
            }
            Row::ExtensionProbe { extension } => extension_names(&mut env, extension),
            Row::WorkspaceProbe => {}
            Row::ExtensionLint { extension, lint } => {
                extension_names(&mut env, extension);
                lint_names(&mut env, lint);
            }
            Row::WorkspaceLint { lint } => lint_names(&mut env, lint),
        }
        lay_context(tracer.child_context(), &mut env, &mut remove);
        Self {
            script: script.to_owned(),
            cwd,
            env,
            remove,
        }
    }

    /// The directory the script starts in.
    pub(crate) fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Runs `with` on the [`Call`] of this script: the script path alone as its argument vector, the standard
    /// input and process group of the binary, and no timeout.
    pub(crate) fn lend<R>(&self, with: impl FnOnce(&Call<'_>) -> R) -> R {
        let args = [self.script.as_os_str()];
        let env: Vec<(&OsStr, &OsStr)> = self
            .env
            .iter()
            .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
            .collect();
        let remove: Vec<&OsStr> = self.remove.iter().map(OsString::as_os_str).collect();
        with(&Call {
            program: Program::Argv,
            args: &args,
            cwd: &self.cwd,
            timeout: None,
            env: &env,
            remove: &remove,
            stdin: Stdin::Inherit,
            group: Group::Inherit,
            interrupts: None,
        })
    }
}

/// `WINTER_EXT_DIR` and the three that follow it: the rest of the base five.
fn extension_names(env: &mut Vec<(OsString, OsString)>, extension: Extension<'_>) {
    env.push(("WINTER_EXT_DIR".into(), extension.source.into()));
    env.push(("WINTER_EXT_PREFIX".into(), extension.prefix.into()));
    env.push(("WINTER_EXT_CONFIG_DIR".into(), extension.config_dir.into()));
    env.push((
        "WINTER_SERVICE_PREFIX".into(),
        extension.service_prefix.into(),
    ));
}

fn port_base_name(name: &str, ports: &Ports, index: i64) -> (OsString, OsString) {
    (
        name.into(),
        ports.port_base_unbounded(index).to_string().into(),
    )
}

fn lint_names(env: &mut Vec<(OsString, OsString)>, lint: Lint<'_>) {
    let paths: Vec<&[u8]> = lint
        .paths
        .iter()
        .map(|path| path.as_os_str().as_bytes())
        .collect();
    env.push(("WINTER_CLI".into(), lint.cli.into()));
    env.push(("WINTER_LINT_SCOPE".into(), lint.scope.into()));
    env.push((
        "WINTER_LINT_PATHS".into(),
        OsString::from_vec(paths.join(&b'\n')),
    ));
}

/// Why a declared script may not start. Each carries the path the declaration resolved to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The resolved path lies outside the declaring directory.
    Escaping(PathBuf),
    /// Nothing is there, or what is there is no regular file: a directory and a dangling link count as
    /// missing.
    Missing(PathBuf),
    /// A regular file the invoking user may not execute.
    NotExecutable(PathBuf),
}

/// The resolved path of the script `declared` in `directory`, or the refusal that applies.
///
/// `declared` is joined to `directory`, or replaces it when absolute.
pub(crate) fn preflight(
    files: &dyn ReadFiles,
    directory: &Path,
    declared: &str,
) -> Result<PathBuf, Refusal> {
    let resolved = files.resolve(&directory.join(declared));
    if !resolved.starts_with(files.resolve(directory)) {
        return Err(Refusal::Escaping(resolved));
    }
    if !files.is_file(&resolved) {
        return Err(Refusal::Missing(resolved));
    }
    if !files.is_executable(&resolved) {
        return Err(Refusal::NotExecutable(resolved));
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::process::ProcessEnv;
    use crate::programs::OsPrograms;
    use crate::trace::{NoTrace, TraceLog};

    /// A tracer whose child context is the one given.
    struct Context(Option<(&'static str, Option<&'static str>)>);

    impl CommandTracer for Context {
        fn command_started(&self, _: &[String], _: TraceLog) {}

        fn child_context(&self) -> Option<(String, Option<String>)> {
            let (parent, state) = self.0?;
            Some((parent.to_owned(), state.map(str::to_owned)))
        }
    }

    const ROOT: &str = "/ws";
    const SCRIPT: &str = "/ext/hook.sh";

    fn ports() -> Ports {
        Ports {
            base_port: 5000,
            ports_per_env: 7,
            env_aliases: Vec::new(),
            envs_per_workspace: 48,
        }
    }

    fn extension() -> Extension<'static> {
        Extension {
            source: Path::new("/ext"),
            prefix: "pre",
            config_dir: Path::new("/ws/.winter/config/missing"),
            service_prefix: "svc",
        }
    }

    fn lint<'a>(scope: &'a str, paths: &'a [PathBuf]) -> Lint<'a> {
        Lint {
            cli: Path::new("/bin/winter"),
            scope,
            paths,
        }
    }

    fn call(row: Row<'_>, tracer: &dyn CommandTracer) -> ScriptCall {
        ScriptCall::new(row, Path::new(ROOT), Path::new(SCRIPT), tracer)
    }

    /// The names a row lays, as strings.
    fn laid(call: &ScriptCall) -> BTreeMap<String, String> {
        call.lend(|call| {
            call.env
                .iter()
                .map(|(name, value)| {
                    (
                        name.to_string_lossy().into_owned(),
                        value.to_string_lossy().into_owned(),
                    )
                })
                .collect()
        })
    }

    fn names(call: &ScriptCall) -> Vec<String> {
        laid(call).into_keys().collect()
    }

    fn base_five() -> Vec<&'static str> {
        vec![
            "WINTER_EXT_CONFIG_DIR",
            "WINTER_EXT_DIR",
            "WINTER_EXT_PREFIX",
            "WINTER_SERVICE_PREFIX",
            "WINTER_WORKSPACE_DIR",
        ]
    }

    fn with(base: &[&str], more: &[&str]) -> Vec<String> {
        let mut all: Vec<String> = base
            .iter()
            .chain(more)
            .map(|name| (*name).to_owned())
            .collect();
        all.sort();
        all
    }

    fn rows<'a>(
        ports: &'a Ports,
        paths: &'a [PathBuf],
    ) -> Vec<(&'static str, Row<'a>, &'static str, Vec<String>)> {
        let lint_names = ["WINTER_CLI", "WINTER_LINT_PATHS", "WINTER_LINT_SCOPE"];
        vec![
            (
                "env hook",
                Row::EnvHook {
                    extension: extension(),
                    ports,
                    env: "feat",
                    index: 3,
                },
                "/ws/feat",
                with(
                    &base_five(),
                    &[
                        "WINTER_WORKSPACE_PORT_BASE",
                        "WINTER_ENV",
                        "WINTER_ENV_INDEX",
                        "WINTER_PORT_BASE",
                    ],
                ),
            ),
            (
                "workspace hook",
                Row::WorkspaceHook {
                    extension: extension(),
                    ports,
                },
                "/ws",
                with(&base_five(), &["WINTER_WORKSPACE_PORT_BASE"]),
            ),
            (
                "extension probe",
                Row::ExtensionProbe {
                    extension: extension(),
                },
                "/ws",
                with(&base_five(), &[]),
            ),
            (
                "workspace probe",
                Row::WorkspaceProbe,
                "/ws",
                with(&["WINTER_WORKSPACE_DIR"], &[]),
            ),
            (
                "extension lint",
                Row::ExtensionLint {
                    extension: extension(),
                    lint: lint("all", paths),
                },
                "/ws",
                with(&base_five(), &lint_names),
            ),
            (
                "workspace lint",
                Row::WorkspaceLint {
                    lint: lint("all", paths),
                },
                "/ws",
                with(&["WINTER_WORKSPACE_DIR"], &lint_names),
            ),
        ]
    }

    #[test]
    fn every_row_lends_the_script_alone_with_the_policy_of_its_seam() {
        let ports = ports();
        let paths = [PathBuf::from("/ws/a")];
        for (label, row, cwd, expected) in rows(&ports, &paths) {
            let call = call(row, &NoTrace);

            call.lend(|lent| {
                assert!(matches!(lent.program, Program::Argv), "{label}");
                assert_eq!(lent.args, [OsStr::new(SCRIPT)], "{label}");
                assert_eq!(lent.cwd, Path::new(cwd), "{label}");
                assert_eq!(lent.timeout, None, "{label}");
                assert!(matches!(lent.stdin, Stdin::Inherit), "{label}");
                assert_eq!(lent.group, Group::Inherit, "{label}");
                assert!(lent.interrupts.is_none(), "{label}");
                assert!(lent.remove.is_empty(), "{label}");
            });
            assert_eq!(names(&call), expected, "{label}");
            assert_eq!(call.cwd(), Path::new(cwd), "{label}");
        }
    }

    #[test]
    fn the_env_hook_writes_the_scope_trio_and_the_workspace_port() {
        let ports = ports();
        let call = call(
            Row::EnvHook {
                extension: extension(),
                ports: &ports,
                env: "feat",
                index: 3,
            },
            &NoTrace,
        );
        let laid = laid(&call);

        assert_eq!(laid["WINTER_ENV"], "feat");
        assert_eq!(laid["WINTER_ENV_INDEX"], "3");
        assert_eq!(laid["WINTER_PORT_BASE"], "5021");
        assert_eq!(laid["WINTER_WORKSPACE_PORT_BASE"], "5000");
        assert_eq!(laid["WINTER_WORKSPACE_DIR"], ROOT);
        assert_eq!(laid["WINTER_EXT_DIR"], "/ext");
        assert_eq!(laid["WINTER_EXT_PREFIX"], "pre");
        assert_eq!(laid["WINTER_SERVICE_PREFIX"], "svc");
    }

    #[test]
    fn an_index_beyond_i64_writes_the_exact_sum() {
        let ports = Ports {
            base_port: i64::MAX,
            ports_per_env: i64::MAX,
            env_aliases: Vec::new(),
            envs_per_workspace: 48,
        };
        let call = call(
            Row::EnvHook {
                extension: extension(),
                ports: &ports,
                env: "feat",
                index: i64::MAX,
            },
            &NoTrace,
        );
        let expected = i128::from(i64::MAX) + i128::from(i64::MAX) * i128::from(i64::MAX);

        assert_eq!(laid(&call)["WINTER_PORT_BASE"], expected.to_string());
        assert_eq!(
            laid(&call)["WINTER_WORKSPACE_PORT_BASE"],
            i64::MAX.to_string()
        );
    }

    #[test]
    fn a_config_dir_that_does_not_exist_is_written_as_given() {
        let call = call(
            Row::ExtensionProbe {
                extension: extension(),
            },
            &NoTrace,
        );

        assert_eq!(
            laid(&call)["WINTER_EXT_CONFIG_DIR"],
            "/ws/.winter/config/missing"
        );
    }

    #[test]
    fn lint_paths_are_joined_by_newlines_and_each_scope_word_is_written() {
        let paths = [PathBuf::from("/ws/a"), PathBuf::from("/ws/b")];
        for word in ["all", "repo", "env", "changed"] {
            let call = call(
                Row::WorkspaceLint {
                    lint: lint(word, &paths),
                },
                &NoTrace,
            );
            let laid = laid(&call);

            assert_eq!(laid["WINTER_LINT_SCOPE"], word);
            assert_eq!(laid["WINTER_LINT_PATHS"], "/ws/a\n/ws/b");
            assert_eq!(laid["WINTER_CLI"], "/bin/winter");
        }
    }

    /// What the child of `call` receives given the invocation environment `pairs`.
    fn received(call: &ScriptCall, pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        let snapshot = ProcessEnv::from_vars(
            pairs
                .iter()
                .map(|&(name, value)| (name.into(), value.into())),
        );
        call.lend(|lent| {
            OsPrograms::new(&snapshot, false)
                .composed(lent)
                .into_iter()
                .map(|(name, value)| {
                    (
                        name.to_string_lossy().into_owned(),
                        value.to_string_lossy().into_owned(),
                    )
                })
                .collect()
        })
    }

    #[test]
    fn a_workspace_scope_row_leaves_the_scope_of_the_invocation_unchanged() {
        let ports = ports();
        let ambient = [
            ("WINTER_ENV", "ambient"),
            ("WINTER_ENV_INDEX", "9"),
            ("WINTER_PORT_BASE", "1"),
        ];
        let paths = [PathBuf::from("/ws/a")];
        for (label, row, _, _) in rows(&ports, &paths) {
            let call = call(row, &NoTrace);
            let child = received(&call, &ambient);

            if label == "env hook" {
                assert_eq!(child["WINTER_ENV"], "feat");
                assert_eq!(child["WINTER_ENV_INDEX"], "3");
                assert_eq!(child["WINTER_PORT_BASE"], "5021");
            } else {
                assert_eq!(child["WINTER_ENV"], "ambient", "{label}");
                assert_eq!(child["WINTER_ENV_INDEX"], "9", "{label}");
                assert_eq!(child["WINTER_PORT_BASE"], "1", "{label}");
            }
        }
    }

    #[test]
    fn no_row_touches_the_git_prompt_the_launch_time_or_the_ssh_command() {
        let ports = ports();
        let paths = [PathBuf::from("/ws/a")];
        for (label, row, _, _) in rows(&ports, &paths) {
            let call = call(row, &Context(Some(("00-a-b-01", None))));

            for name in [
                "GIT_TERMINAL_PROMPT",
                "WINTER_LAUNCH_TIME",
                "GIT_SSH_COMMAND",
            ] {
                assert!(!names(&call).iter().any(|laid| laid == name), "{label}");
                call.lend(|lent| {
                    assert!(
                        !lent.remove.iter().any(|removed| *removed == name),
                        "{label}"
                    );
                });
            }
        }
    }

    #[test]
    fn a_traceparent_alone_replaces_the_inherited_one_and_removes_the_tracestate() {
        let call = call(
            Row::WorkspaceProbe,
            &Context(Some(("00-new-parent-01", None))),
        );
        let child = received(
            &call,
            &[("TRACEPARENT", "00-old-parent-01"), ("TRACESTATE", "old=1")],
        );

        assert_eq!(child["TRACEPARENT"], "00-new-parent-01");
        assert!(!child.contains_key("TRACESTATE"));
    }

    #[test]
    fn a_context_with_a_tracestate_sets_both() {
        let call = call(
            Row::WorkspaceProbe,
            &Context(Some(("00-new-parent-01", Some("new=2")))),
        );
        let child = received(
            &call,
            &[("TRACEPARENT", "00-old-parent-01"), ("TRACESTATE", "old=1")],
        );

        assert_eq!(child["TRACEPARENT"], "00-new-parent-01");
        assert_eq!(child["TRACESTATE"], "new=2");
    }

    #[test]
    fn no_context_passes_both_inherited_values_through() {
        let call = call(Row::WorkspaceProbe, &Context(None));
        let child = received(
            &call,
            &[("TRACEPARENT", "00-old-parent-01"), ("TRACESTATE", "old=1")],
        );

        assert_eq!(child["TRACEPARENT"], "00-old-parent-01");
        assert_eq!(child["TRACESTATE"], "old=1");
    }
}

#[cfg(test)]
mod preflight_tests {
    use super::*;
    use crate::files::MemoryFiles;

    const DIR: &str = "/ext";

    fn run(files: &MemoryFiles, declared: &str) -> Result<PathBuf, Refusal> {
        preflight(files, Path::new(DIR), declared)
    }

    #[test]
    fn an_executable_file_answers_its_resolved_path() {
        let files = MemoryFiles::default().with_mode("/ext/hooks/init.sh", b"", 0o755);
        assert_eq!(
            run(&files, "hooks/init.sh"),
            Ok(PathBuf::from("/ext/hooks/init.sh"))
        );
    }

    #[test]
    fn a_missing_path_a_directory_and_a_dangling_link_are_missing() {
        let files = MemoryFiles::default()
            .dir("/ext/hooks")
            .link("/ext/dangling.sh", "gone.sh");
        assert_eq!(
            run(&files, "absent.sh"),
            Err(Refusal::Missing("/ext/absent.sh".into()))
        );
        assert_eq!(
            run(&files, "hooks"),
            Err(Refusal::Missing("/ext/hooks".into()))
        );
        assert_eq!(
            run(&files, "dangling.sh"),
            Err(Refusal::Missing("/ext/gone.sh".into()))
        );
    }

    #[test]
    fn a_file_without_an_execute_bit_is_not_executable() {
        let files = MemoryFiles::default().with_mode("/ext/run.sh", b"", 0o644);
        assert_eq!(
            run(&files, "run.sh"),
            Err(Refusal::NotExecutable("/ext/run.sh".into()))
        );
    }

    #[test]
    fn a_path_that_leaves_the_directory_is_escaping_before_any_later_check() {
        // None of these exist, so a later check would answer missing.
        let files = MemoryFiles::default()
            .with_mode("/other/real.sh", b"", 0o755)
            .link("/ext/out.sh", "/other/real.sh");
        assert_eq!(
            run(&files, "../outside.sh"),
            Err(Refusal::Escaping("/outside.sh".into()))
        );
        assert_eq!(
            run(&files, "/etc/passwd"),
            Err(Refusal::Escaping("/etc/passwd".into()))
        );
        assert_eq!(
            run(&files, "out.sh"),
            Err(Refusal::Escaping("/other/real.sh".into()))
        );
    }

    #[test]
    fn a_link_to_another_file_inside_answers_that_files_resolved_path() {
        let files = MemoryFiles::default()
            .with_mode("/ext/real.sh", b"", 0o755)
            .link("/ext/alias.sh", "real.sh");
        assert_eq!(run(&files, "alias.sh"), Ok(PathBuf::from("/ext/real.sh")));
    }

    #[test]
    fn a_declaring_directory_reached_through_a_link_still_holds_its_script() {
        let files = MemoryFiles::default()
            .with_mode("/real/ext/run.sh", b"", 0o755)
            .link("/linked", "/real");
        assert_eq!(
            preflight(&files, Path::new("/linked/ext"), "run.sh"),
            Ok(PathBuf::from("/real/ext/run.sh"))
        );
    }
}
