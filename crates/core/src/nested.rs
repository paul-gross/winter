//! The calls into the CLI of a nested workspace: the environment a child of one is given.
//!
//! Everything here is read from the environment snapshot of the invocation and the tracer port; nothing touches
//! the file system.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};

use crate::process::ProcessEnv;
use crate::trace::CommandTracer;

pub(crate) mod delegate;
pub(crate) mod state;
pub(crate) mod teardown;

/// The variable that holds the workspace roots of the nested calls an invocation runs in, outermost first,
/// joined with `:`.
pub const CHAIN: &str = "WINTER_NESTED_CHAIN";

const TRACEPARENT: &str = "TRACEPARENT";
const TRACESTATE: &str = "TRACESTATE";

/// How the environment of a child differs from that of the invocation: the names left out, and the values laid
/// over it. The names are removed first.
#[derive(Debug, Default)]
pub struct Scrub {
    pub remove: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
}

/// The snapshot without what ties a child to the enclosing workspace: its `WINTER_*` variables but the logging
/// and tracing ones, its virtual environment, and that environment's `bin` directory on `PATH`.
pub(crate) fn scrubbed(snapshot: &ProcessEnv) -> Scrub {
    let mut remove: Vec<OsString> = snapshot
        .names()
        .filter(|name| {
            let name = name.as_bytes();
            name.starts_with(b"WINTER_")
                && name != b"WINTER_LOG_LEVEL"
                && !name.starts_with(b"WINTER_OTEL_")
        })
        .map(OsStr::to_owned)
        .collect();
    remove.push("VIRTUAL_ENV".into());
    let mut env = Vec::new();
    if let (Some(virtual_env), Some(path)) = (snapshot.get("VIRTUAL_ENV"), snapshot.get("PATH")) {
        let dropped = normalise(&Path::new(virtual_env).join("bin"));
        let kept: Vec<&[u8]> = path
            .as_bytes()
            .split(|byte| *byte == b':')
            .filter(|entry| normalise(Path::new(OsStr::from_bytes(entry))) != dropped)
            .collect();
        env.push(("PATH".into(), OsString::from_vec(kept.join(&b':'))));
    }
    Scrub { remove, env }
}

/// The roots [`CHAIN`] of the snapshot holds, outermost first, its empty entries dropped. An absent variable
/// is an empty chain.
pub fn chain(snapshot: &ProcessEnv) -> Vec<PathBuf> {
    snapshot
        .get(CHAIN)
        .unwrap_or_default()
        .as_bytes()
        .split(|byte| *byte == b':')
        .filter(|entry| !entry.is_empty())
        .map(|entry| PathBuf::from(OsStr::from_bytes(entry)))
        .collect()
}

/// The environment of a nested CLI call: that of [`scrubbed`], then [`CHAIN`] holding the snapshot's chain and
/// `own_root`, then the trace context `tracer` gives a child. `own_root` is this invocation's workspace root,
/// which the caller hands in resolved. Without a trace context, `TRACEPARENT` and `TRACESTATE` stay as the
/// snapshot holds them.
pub fn child_environment(
    snapshot: &ProcessEnv,
    own_root: &Path,
    tracer: &dyn CommandTracer,
) -> Scrub {
    let mut scrub = scrubbed(snapshot);
    let mut roots = chain(snapshot);
    roots.push(own_root.to_owned());
    let roots: Vec<&[u8]> = roots
        .iter()
        .map(|root| root.as_os_str().as_bytes())
        .collect();
    scrub
        .env
        .push((CHAIN.into(), OsString::from_vec(roots.join(&b':'))));
    if let Some((traceparent, tracestate)) = tracer.child_context() {
        scrub.env.push((TRACEPARENT.into(), traceparent.into()));
        match tracestate {
            Some(tracestate) => scrub.env.push((TRACESTATE.into(), tracestate.into())),
            // An overlay cannot unset a name, and the snapshot's state belongs to another parent.
            None => scrub.remove.push(TRACESTATE.into()),
        }
    }
    scrub
}

/// `path` without `.`, with each `..` taken out together with the name before it, and without repeated or
/// trailing `/`. It is lexical: no symbolic link is followed. A `..` at the root stays at the root, and one
/// that no name precedes in a relative path is kept.
fn normalise(path: &Path) -> PathBuf {
    let mut kept: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match (component, kept.last()) {
            (Component::CurDir, _) | (Component::ParentDir, Some(Component::RootDir)) => {}
            (Component::ParentDir, Some(Component::Normal(_))) => {
                kept.pop();
            }
            _ => kept.push(component),
        }
    }
    kept.iter().collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::files::{MemoryFiles, ReadFiles};
    use crate::programs::{Call, OsPrograms, Program, Stdin};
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

    /// The whole environment a nested CLI call receives from the program port.
    fn received(
        pairs: &[(&str, &str)],
        own_root: &Path,
        tracer: &dyn CommandTracer,
    ) -> BTreeMap<String, String> {
        let snapshot = env(pairs);
        let scrub = child_environment(&snapshot, own_root, tracer);
        let remove: Vec<&OsStr> = scrub.remove.iter().map(OsString::as_os_str).collect();
        let set: Vec<(&OsStr, &OsStr)> = scrub
            .env
            .iter()
            .map(|(name, value)| (name.as_os_str(), value.as_os_str()))
            .collect();
        OsPrograms::new(&snapshot, false)
            .composed(&Call {
                program: Program::Winter,
                args: &[],
                cwd: Path::new("/child"),
                timeout: None,
                env: &set,
                remove: &remove,
                stdin: Stdin::Inherit,
            })
            .into_iter()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn an_absent_chain_is_empty_and_empty_entries_are_dropped() {
        assert_eq!(chain(&env(&[])), Vec::<PathBuf>::new());
        assert_eq!(chain(&env(&[(CHAIN, "")])), Vec::<PathBuf>::new());
        assert_eq!(
            chain(&env(&[(CHAIN, "a::b:")])),
            ["a", "b"].map(PathBuf::from)
        );
    }

    #[test]
    fn the_childs_chain_is_the_snapshots_then_the_own_root() {
        for (pairs, held) in [
            (&[(CHAIN, "/outer::/middle:")][..], "/outer:/middle:/own"),
            (&[], "/own"),
        ] {
            let environment = received(pairs, Path::new("/own"), &NoTrace);

            assert_eq!(environment[CHAIN], held);
        }
    }

    #[test]
    fn a_chain_that_is_not_utf_8_keeps_its_bytes() {
        let snapshot =
            ProcessEnv::from_vars([(CHAIN.into(), OsString::from_vec(b"/outer\xff".to_vec()))]);

        let scrub = child_environment(&snapshot, Path::new("/own"), &NoTrace);

        let held = OsString::from_vec(b"/outer\xff:/own".to_vec());
        assert_eq!(scrub.env, [(OsString::from(CHAIN), held)]);
    }

    #[test]
    fn a_root_reached_through_a_link_is_written_as_the_caller_resolved_it() {
        let files = MemoryFiles::default()
            .dir("/real/own")
            .link("/via", "/real/own");

        let environment = received(&[], &files.resolve(Path::new("/via")), &NoTrace);

        assert_eq!(environment[CHAIN], "/real/own");
    }

    #[test]
    fn a_nested_call_sees_nothing_of_the_enclosing_workspace_and_keeps_the_locale() {
        let environment = received(
            &[
                ("WINTER_ENV", "alpha"),
                ("WINTER_WORKSPACE", "/ws"),
                ("WINTER_LAUNCH_TIME", "1700000000000000000"),
                ("WINTER_LOG_LEVEL", "debug"),
                ("WINTER_OTEL_EXPORTER_OTLP_ENDPOINT", "x"),
                ("VIRTUAL_ENV", "/venv"),
                ("PATH", "/venv/bin:/bin"),
                ("LANGUAGE", "de"),
                ("LC_ALL", "de_DE.UTF-8"),
            ],
            Path::new("/own"),
            &NoTrace,
        );

        let expected = [
            ("GIT_SSH_COMMAND", environment["GIT_SSH_COMMAND"].as_str()),
            ("LANGUAGE", "de"),
            ("LC_ALL", "de_DE.UTF-8"),
            ("PATH", "/bin"),
            ("WINTER_LOG_LEVEL", "debug"),
            (CHAIN, "/own"),
            ("WINTER_OTEL_EXPORTER_OTLP_ENDPOINT", "x"),
        ];
        let held: Vec<(&str, &str)> = environment
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(held, expected);
    }

    #[test]
    fn the_trace_context_of_the_tracer_replaces_that_of_the_snapshot() {
        let snapshot = [("TRACEPARENT", "outer-parent"), ("TRACESTATE", "outer=1")];
        for (context, parent, state) in [
            (Some(("parent", Some("own=2"))), "parent", Some("own=2")),
            (Some(("parent", None)), "parent", None),
            (None, "outer-parent", Some("outer=1")),
        ] {
            let environment = received(&snapshot, Path::new("/own"), &Context(context));

            assert_eq!(environment["TRACEPARENT"], parent, "{context:?}");
            assert_eq!(
                environment.get("TRACESTATE").map(String::as_str),
                state,
                "{context:?}"
            );
        }
    }

    fn env(pairs: &[(&str, &str)]) -> ProcessEnv {
        ProcessEnv::from_vars(
            pairs
                .iter()
                .map(|&(name, value)| (name.into(), value.into())),
        )
    }

    fn path_of(virtual_env: &str, path: &str) -> OsString {
        let scrub = scrubbed(&env(&[("VIRTUAL_ENV", virtual_env), ("PATH", path)]));
        let [(name, value)] = scrub.env.as_slice() else {
            panic!("one variable: {:?}", scrub.env);
        };
        assert_eq!(name, "PATH");
        value.clone()
    }

    #[test]
    fn every_spelling_of_the_virtual_environments_bin_leaves_the_path() {
        for virtual_env in ["/venv", "/venv/", "/./venv", "/other/../venv"] {
            let path = "/venv/./bin:/a:/venv/bin/:/venv//bin:/venv/lib/../bin:/../venv/bin:/b";

            assert_eq!(path_of(virtual_env, path), "/a:/b", "{virtual_env}");
        }
    }

    #[test]
    fn the_entries_that_stay_keep_their_bytes_and_their_order() {
        let path = "/a/./x/::/venv/bin/sub:venv/bin:../venv/bin:/venv";

        assert_eq!(path_of("/venv", path), path);
    }

    #[test]
    fn a_relative_path_keeps_the_parents_nothing_precedes() {
        for (path, normal) in [
            ("../bin", "../bin"),
            ("../../a/../bin", "../../bin"),
            ("a/../../bin", "../bin"),
            ("./a/./b/", "a/b"),
            ("/../a", "/a"),
        ] {
            assert_eq!(normalise(Path::new(path)).as_os_str(), normal, "{path}");
        }
    }

    #[test]
    fn the_path_stays_unless_both_the_virtual_environment_and_the_path_are_held() {
        for pairs in [&[("PATH", "/venv/bin")], &[("VIRTUAL_ENV", "/venv")]] {
            let scrub = scrubbed(&env(pairs));

            assert!(scrub.env.is_empty(), "{:?}", scrub.env);
            assert_eq!(scrub.remove, ["VIRTUAL_ENV"]);
        }
    }

    #[test]
    fn the_enclosing_workspaces_variables_are_removed_but_the_logging_and_tracing_ones() {
        let scrub = scrubbed(&env(&[
            ("WINTER_ENV", "alpha"),
            ("WINTER_NESTED_CHAIN", "/ws"),
            ("WINTER_LOG_LEVEL", "debug"),
            ("WINTER_OTEL_ENDPOINT", "x"),
            ("HOME", "/home/a"),
        ]));
        let mut remove = scrub.remove;
        remove.sort();

        assert_eq!(remove, ["VIRTUAL_ENV", "WINTER_ENV", "WINTER_NESTED_CHAIN"]);
    }
}
