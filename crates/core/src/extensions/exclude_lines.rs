//! The extra exclude lines of one eligible repository: its skill and agent globs, then its declared `[excludes]`
//! paths and space-kind rules. Pure over the read port: it writes nothing and creates no directory.

use std::ffi::OsString;
use std::path::{Component, Path};

use super::{Contribution, Extension, adopts, load_manifest};
use crate::bootstrap;
use crate::config_model::{Workspace, space_dir};
use crate::init_events::Emit;
use crate::ports::Ports;
use crate::process::Homes;
use crate::termination::{RepoError, RepoMessage, Termination};

/// The nine glob lines of an extension of `prefix`, in the order the exclude file keeps them.
fn globs(prefix: &str) -> Vec<String> {
    [
        ".claude/skills/{p}-*",
        ".claude/skills/{p}",
        ".codex/skills/{p}-*",
        ".codex/skills/{p}",
        ".opencode/skill/{p}-*",
        ".opencode/skill/{p}",
        ".claude/agents/{p}-*",
        ".codex/agents/{p}-*",
        ".opencode/agent/{p}-*",
    ]
    .map(|line| line.replace("{p}", prefix))
    .to_vec()
}

/// What a space kind turns into.
#[derive(Debug, PartialEq, Eq)]
enum Rule {
    /// The kind lies outside the workspace root: no rule, no message.
    Outside,
    /// The kind is the workspace root itself.
    Root,
    Line(String),
}

/// `path` with `.` and `..` folded lexically; no link is resolved.
fn normalized(path: &Path) -> Vec<OsString> {
    let mut parts: Vec<OsString> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.last().is_some_and(|last| {
                    Path::new(last)
                        .components()
                        .next()
                        .is_some_and(|c| matches!(c, Component::Normal(_)))
                }) {
                    parts.pop();
                }
            }
            other => parts.push(other.as_os_str().to_owned()),
        }
    }
    parts
}

/// One component with `\ * ? [ ]` backslash-escaped and a trailing space escaped as well.
fn escaped(component: &str) -> String {
    let mut out = String::with_capacity(component.len());
    for c in component.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ']') {
            out.push('\\');
        }
        out.push(c);
    }
    if out.ends_with(' ') {
        out.pop();
        out.push_str("\\ ");
    }
    out
}

/// The exclude rule of the space kind `kind`.
fn rule(workspace: &Workspace, homes: &Homes, kind: &str) -> Rule {
    let dir = normalized(&space_dir(
        &workspace.config.space,
        &workspace.root,
        homes,
        kind,
    ));
    let root = normalized(&workspace.root);
    if dir == root {
        return Rule::Root;
    }
    if !dir.starts_with(&root) {
        return Rule::Outside;
    }
    let mut line = String::from("/");
    for component in &dir[root.len()..] {
        line.push_str(&escaped(&component.to_string_lossy()));
        line.push('/');
    }
    Rule::Line(line)
}

fn report(
    emit: &mut Emit<'_>,
    repository: &Extension,
    message: RepoMessage,
) -> Result<(), Termination> {
    let error = RepoError {
        message,
        program: None,
        subcommand: None,
        args: Vec::new(),
        cwd: None,
        exit: None,
        stderr: None,
    };
    bootstrap::error(emit, &repository.name, error.to_string())
}

/// The extra lines of `repository`'s exclude block, and whether its declarations held.
///
/// `false` fails the run. A declaration is applied whole or not at all. Nothing is written.
pub fn extra(
    ports: &Ports<'_>,
    workspace: &Workspace,
    homes: &Homes,
    repository: &Extension,
    emit: &mut Emit<'_>,
) -> Result<(Vec<String>, bool), Termination> {
    if !adopts(
        workspace.config.adopt_extensions,
        repository,
        Contribution::ExcludeGlobs,
    ) {
        return Ok((Vec::new(), true));
    }
    let manifest = match load_manifest(ports.files, repository, repository.manifest) {
        Ok(manifest) => manifest,
        Err(error) => {
            let holds = !matches!(error, super::ManifestError::ExcludesDeclaration(_));
            report(emit, repository, RepoMessage::Manifest(error))?;
            return Ok((Vec::new(), holds));
        }
    };
    let mut lines = globs(&manifest.prefix);
    let mut declared = manifest.exclude_paths.clone();
    for kind in &manifest.exclude_space_kinds {
        match rule(workspace, homes, kind) {
            Rule::Outside => {}
            Rule::Root => {
                report(
                    emit,
                    repository,
                    RepoMessage::ExcludeSpaceKindIsRoot { kind: kind.clone() },
                )?;
                return Ok((globs(&manifest.prefix), false));
            }
            Rule::Line(line) => declared.push(line),
        }
    }
    for line in declared {
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    Ok((lines, true))
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::*;
    use crate::config_load;
    use crate::extensions::{ExtensionKind, Membership};
    use crate::files::{Edit, MemoryFiles, WriteFiles};
    use crate::init_events::InitEvent;
    use crate::programs::{Call, Finished, RunPrograms};
    use crate::trace::NoTrace;

    /// Records every write and directory creation; it performs none.
    #[derive(Default)]
    struct Writer(Mutex<usize>);

    impl Writer {
        fn note(&self) -> io::Result<()> {
            *self.0.lock().expect("the record") += 1;
            Ok(())
        }
    }

    impl WriteFiles for Writer {
        fn symlink(&self, _: &Path, _: &Path) -> io::Result<()> {
            self.note()
        }
        fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
            self.note()
        }
        fn rename_new(&self, _: &Path, _: &Path) -> io::Result<()> {
            self.note()
        }
        fn exchange(&self, _: &Path, _: &Path) -> io::Result<()> {
            self.note()
        }
        fn copy_tree(&self, _: &Path, _: &Path) -> io::Result<()> {
            self.note()
        }
        fn replace(&self, _: &Path, _: Option<u32>, _: &[u8]) -> io::Result<()> {
            self.note()
        }
        fn writable_mode(&self, _: &Path) -> io::Result<u32> {
            Ok(0o644)
        }
        fn create_dir_all(&self, _: &Path) -> io::Result<()> {
            self.note()
        }
        fn remove(&self, _: &Path) -> io::Result<()> {
            self.note()
        }
        fn remove_empty_dir(&self, _: &Path) -> io::Result<()> {
            self.note()
        }
        fn update(&self, _: &Path, _: &mut Edit<'_>) -> io::Result<bool> {
            self.note().map(|()| false)
        }
    }

    struct NoPrograms;

    impl RunPrograms for NoPrograms {
        fn run(&self, call: &Call<'_>) -> io::Result<Finished> {
            panic!("a program was started: {:?}", call.args)
        }
    }

    fn user(_: &str) -> Option<PathBuf> {
        None
    }

    fn homes() -> Homes {
        Homes {
            own: Some(PathBuf::from("/home/me")),
            user,
        }
    }

    fn extension(membership: Membership, prefix: Option<&str>) -> Extension {
        Extension {
            name: "kit-repo".into(),
            kind: ExtensionKind::Standalone,
            membership,
            manifest: true,
            source: PathBuf::from("/src/kit"),
            prefix: prefix.map(str::to_owned),
            load: None,
            entry: None,
            config_dir: PathBuf::from("/ws/.winter/config/kit-repo"),
        }
    }

    struct Outcome {
        lines: Vec<String>,
        holds: bool,
        errors: Vec<(String, String)>,
        writes: usize,
    }

    fn run_with(config: &str, manifest: Option<&str>, extension: &Extension) -> Outcome {
        run_with_homes(config, manifest, extension, &homes())
    }

    fn run_with_homes(
        config: &str,
        manifest: Option<&str>,
        extension: &Extension,
        homes: &Homes,
    ) -> Outcome {
        let mut files = MemoryFiles::default().with("/ws/.winter/config.toml", config.as_bytes());
        if let Some(text) = manifest {
            files = files.with("/src/kit/winter-ext.toml", text.as_bytes());
        }
        let workspace = config_load::load(&files, Path::new("/ws")).expect("a workspace");
        let writer = Writer::default();
        let ports = Ports {
            files: &files,
            writer: &writer,
            programs: &NoPrograms,
            tracer: &NoTrace,
        };
        let mut errors = Vec::new();
        let (lines, holds) = extra(&ports, &workspace, homes, extension, &mut |event| {
            match event {
                InitEvent::RepoError { repo, error } => errors.push((repo, error)),
                other => panic!("unexpected event: {other:?}"),
            }
            Ok(())
        })
        .expect("no termination");
        let writes = *writer.0.lock().expect("the record");
        Outcome {
            lines,
            holds,
            errors,
            writes,
        }
    }

    fn adopt(mode: &str) -> String {
        format!("adopt_extensions = \"{mode}\"\n")
    }

    fn globs_of(prefix: &str) -> Vec<String> {
        globs(prefix)
    }

    #[test]
    fn an_adopted_extension_without_excludes_gives_the_nine_globs_in_order() {
        let out = run_with(
            &adopt("all"),
            Some("prefix = \"kit\"\n"),
            &extension(Membership::Adopted, Some("kit")),
        );
        assert_eq!(
            out.lines,
            [
                ".claude/skills/kit-*",
                ".claude/skills/kit",
                ".codex/skills/kit-*",
                ".codex/skills/kit",
                ".opencode/skill/kit-*",
                ".opencode/skill/kit",
                ".claude/agents/kit-*",
                ".codex/agents/kit-*",
                ".opencode/agent/kit-*",
            ]
        );
        assert!(out.holds && out.errors.is_empty());
        assert_eq!(out.writes, 0);
    }

    #[test]
    fn declared_paths_then_kind_rules_follow_the_globs_without_duplicates() {
        let config = format!(
            "{}[space]\nroot = \".\"\n[space.kinds]\nnotes = \"a\"\n",
            adopt("all")
        );
        let manifest =
            "[excludes]\npaths = [\"/a/\", \"b\"]\nspace_kinds = [\"notes\", \"plans\"]\n";
        let out = run_with(
            &config,
            Some(manifest),
            &extension(Membership::Adopted, Some("kit")),
        );
        let mut expected = globs_of("kit");
        expected.extend(["/a/", "/b", "/plans/"].map(String::from));
        assert_eq!(out.lines, expected);
        assert!(out.holds && out.errors.is_empty());
        assert_eq!(out.writes, 0);
    }

    #[test]
    fn a_member_the_mode_does_not_adopt_gives_nothing_and_reads_no_manifest() {
        let broken = Some("not toml [");
        for (mode, membership) in [("all", Membership::OptedOut), ("none", Membership::Adopted)] {
            let out = run_with(&adopt(mode), broken, &extension(membership, None));
            assert!(out.lines.is_empty() && out.holds, "{mode}");
            assert!(out.errors.is_empty());
            assert_eq!(out.writes, 0);
        }
    }

    #[test]
    fn a_manifestless_standalone_under_all_gives_the_globs_of_its_name() {
        let mut member = extension(Membership::Adopted, None);
        member.manifest = false;
        let out = run_with(&adopt("all"), None, &member);
        assert_eq!(out.lines, globs_of("kit-repo"));
        assert!(out.holds && out.errors.is_empty());
    }

    #[test]
    fn a_malformed_excludes_table_is_one_error_and_fails() {
        let out = run_with(
            &adopt("all"),
            Some("[excludes]\nbogus = 1\n"),
            &extension(Membership::Adopted, Some("kit")),
        );
        assert!(out.lines.is_empty() && !out.holds);
        assert_eq!(out.errors.len(), 1);
        assert_eq!(out.errors[0].0, "kit-repo");
        assert_eq!(out.writes, 0);
    }

    #[test]
    fn a_manifest_that_is_not_toml_is_one_error_and_does_not_fail() {
        let out = run_with(
            &adopt("all"),
            Some("not toml ["),
            &extension(Membership::Adopted, Some("kit")),
        );
        assert!(out.lines.is_empty() && out.holds);
        assert_eq!(out.errors.len(), 1);
        assert_eq!(out.writes, 0);
    }

    #[test]
    fn a_kind_that_resolves_to_the_root_keeps_only_the_globs_and_fails() {
        for written in [".", "a/.."] {
            let config = format!(
                "{}[space]\nroot = \".\"\n[space.kinds]\nk = \"{written}\"\n",
                adopt("all")
            );
            let out = run_with(
                &config,
                Some("[excludes]\npaths = [\"/a/\"]\nspace_kinds = [\"k\"]\n"),
                &extension(Membership::Adopted, Some("kit")),
            );
            assert_eq!(out.lines, globs_of("kit"), "{written}");
            assert!(!out.holds);
            assert_eq!(out.errors.len(), 1);
            assert_eq!(out.writes, 0);
        }
    }

    #[test]
    fn a_kind_outside_the_root_gives_no_rule_and_no_event() {
        let config = format!(
            "{}[space]\nroot = \".\"\n[space.kinds]\nk = \"~/own\"\n",
            adopt("all")
        );
        let out = run_with(
            &config,
            Some("[excludes]\nspace_kinds = [\"k\"]\n"),
            &extension(Membership::Adopted, Some("kit")),
        );
        assert_eq!(out.lines, globs_of("kit"));
        assert!(out.holds && out.errors.is_empty());
    }

    #[test]
    fn a_tilde_root_with_repeated_slashes_gives_the_same_rule_as_one_slash() {
        let at_root = Homes {
            own: Some(PathBuf::from("/ws")),
            user,
        };
        for written in ["~/art", "~//art"] {
            let config = format!("{}[space]\nroot = \"{written}\"\n", adopt("all"));
            let out = run_with_homes(
                &config,
                Some("[excludes]\nspace_kinds = [\"k\"]\n"),
                &extension(Membership::Adopted, Some("kit")),
                &at_root,
            );
            assert_eq!(
                out.lines.last().map(String::as_str),
                Some("/art/k/"),
                "{written}"
            );
            assert!(out.holds && out.errors.is_empty());
        }
    }

    #[test]
    fn kind_directories_are_escaped_component_by_component() {
        let cases = [
            ("a*b", "/a\\*b/"),
            ("[x]", "/\\[x\\]/"),
            ("c\\\\d", "/c\\\\d/"),
            ("e ", "/e\\ /"),
        ];
        for (written, rule_line) in cases {
            let config = format!(
                "{}[space]\nroot = \".\"\n[space.kinds]\nk = \"{written}\"\n",
                adopt("all")
            );
            let out = run_with(
                &config,
                Some("[excludes]\nspace_kinds = [\"k\"]\n"),
                &extension(Membership::Adopted, Some("kit")),
            );
            assert_eq!(out.lines.last().map(String::as_str), Some(rule_line));
            assert!(out.holds && out.errors.is_empty());
            assert_eq!(out.writes, 0);
        }
    }

    #[test]
    fn a_parent_beyond_the_filesystem_root_keeps_the_root() {
        assert_eq!(normalized(Path::new("/..")), normalized(Path::new("/")));
        assert_eq!(
            normalized(Path::new("/a/../../b")),
            normalized(Path::new("/b"))
        );
    }

    #[test]
    fn escaping_and_rules_are_pure_text() {
        assert_eq!(escaped("plain"), "plain");
        assert_eq!(escaped("a b "), "a b\\ ");
    }
}
