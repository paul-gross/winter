//! Component coverage of ignore declarations against an isolated workspace.
use std::{fs, path::PathBuf};
use winter_workspace_core::{
    CheckStatus, Exemptions, IgnoreRule, LintFinding, LintScope, LintScopeKind, OsFiles,
};
use winter_workspace_test_support::{TempTree, WorkspaceBuilder};

const CONFIG: &str =
    "[[project_repository]]\nname = 'api'\n\n[[project_repository]]\nname = 'web'\n";
const WS_FIX: &str =
    "Fix the declaration or remove it. A rule winter cannot read suppresses nothing.";
const REPO_FIX: &str = "Fix the ignore declaration — as written it suppresses nothing.";

struct Fixture {
    _tree: TempTree,
    root: PathBuf,
}
impl Fixture {
    fn new(extra: &str) -> Self {
        let tree = TempTree::new().expect("isolated tree");
        let root = WorkspaceBuilder::new(&tree)
            .config(&format!("{CONFIG}\n{extra}"))
            .build()
            .expect("workspace")
            .root;
        for dir in ["projects/api", "projects/web", "alpha/api"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        Self { _tree: tree, root }
    }
    fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    fn scope(&self, kind: LintScopeKind, paths: &[&str]) -> LintScope {
        LintScope {
            kind,
            paths: paths.iter().map(|p| self.root.join(p)).collect(),
        }
    }
    fn apply(
        &self,
        scope: &LintScope,
        findings: Vec<LintFinding>,
    ) -> winter_workspace_core::IgnoreOutcome {
        Exemptions::new(&OsFiles, &self.root).apply(findings, scope)
    }
}
fn finding(check: &str, file: Option<&str>) -> LintFinding {
    LintFinding {
        source: "test".into(),
        check: check.into(),
        status: CheckStatus::Warn,
        message: "finding".into(),
        file: file.map(str::to_owned),
        line: None,
        remediation: None,
    }
}
fn diagnostic(d: &LintFinding, status: CheckStatus, file: &str, remediation: &str) {
    assert_eq!(d.source, "core");
    assert_eq!(d.check, "lint-ignore");
    assert_eq!(d.status, status);
    assert_eq!(d.file.as_deref(), Some(file));
    assert_eq!(d.remediation.as_deref(), Some(remediation));
}

#[test]
fn repository_rules_match_by_check_and_path_and_keep_fileless_findings() {
    let f = Fixture::new("");
    f.write("projects/api/winter-ext.toml", "name = 'api'\n[lint.ignore]\npaths = ['fixtures/**', '**']\n[lint.ignore.checks]\nfile-size = ['big/*.md']\n");
    let scope = f.scope(LintScopeKind::Repo, &["projects/api"]);
    let out = f.apply(
        &scope,
        vec![
            finding("any", Some("projects/api/fixtures/a.md")),
            finding("x", None),
            finding("x", Some("")),
            finding("x", Some("bad\0path")),
        ],
    );
    assert_eq!(out.ignored.len(), 1);
    assert_eq!(
        out.ignored[0].1.label(),
        "api [lint.ignore] paths = \"fixtures/**\""
    );
    assert_eq!(
        out.kept,
        vec![
            finding("x", None),
            finding("x", Some("")),
            finding("x", Some("bad\0path"))
        ]
    );
    assert_eq!(out.diagnostics.len(), 2);

    f.write("projects/api/winter-ext.toml", "name = 'api'\n[lint.ignore]\npaths = 'fixtures/**'\n[lint.ignore.checks]\nfile-size = ['big/*.md']\n");
    let out = f.apply(
        &scope,
        vec![
            finding("file-size", Some("projects/api/big/x.md")),
            finding("extractability", Some("projects/api/big/x.md")),
            finding("file-size", Some("projects/api/big/sub/x.md")),
        ],
    );
    assert_eq!(out.ignored.len(), 1);
    assert_eq!(
        out.ignored[0].0,
        finding("file-size", Some("projects/api/big/x.md"))
    );
    assert_eq!(
        out.ignored[0].1.label(),
        "api [lint.ignore.checks] file-size = \"big/*.md\""
    );
    assert_eq!(
        out.kept,
        vec![
            finding("extractability", Some("projects/api/big/x.md")),
            finding("file-size", Some("projects/api/big/sub/x.md")),
        ]
    );
    assert_eq!(out.diagnostics.len(), 1);
}

#[test]
fn workspace_rules_bind_repositories_and_root_and_local_replaces_shared() {
    let f = Fixture::new(
        "[lint.ignore]\nrepos = ['web']\npaths = 'notes/*.md'\n[lint.ignore.repo.\"api\".checks]\nfile-size = ['x/**']\n",
    );
    for (scope, file, check, label) in [
        (
            f.scope(LintScopeKind::Repo, &["projects/web"]),
            "projects/web/a.md",
            "x",
            "workspace [lint.ignore] repos = \"web\"",
        ),
        (
            f.scope(LintScopeKind::Env, &["alpha/api"]),
            "alpha/api/x/y.md",
            "file-size",
            "workspace [lint.ignore.repo.\"api\".checks] file-size = \"x/**\"",
        ),
        (
            f.scope(LintScopeKind::All, &["notes"]),
            "notes/a.md",
            "x",
            "workspace [lint.ignore] paths = \"notes/*.md\"",
        ),
    ] {
        let out = f.apply(&scope, vec![finding(check, Some(file))]);
        assert!(out.kept.is_empty());
        assert!(
            out.diagnostics
                .iter()
                .all(|d| d.message.starts_with("stale ignore rule"))
        );
        assert_eq!(out.ignored.len(), 1);
        assert_eq!(out.ignored[0].1.label(), label);
    }
    f.write(
        ".winter/config.local.toml",
        "[lint.ignore]\npaths = 'other/**'\n",
    );
    let out = f.apply(
        &f.scope(LintScopeKind::All, &["notes"]),
        vec![finding("x", Some("notes/a.md"))],
    );
    assert_eq!(out.kept.len(), 1);
    assert!(out.ignored.is_empty());
}

#[test]
fn repository_rule_precedes_workspace_rule() {
    let f = Fixture::new("[lint.ignore]\nrepos = ['api']\n");
    f.write(
        "projects/api/winter-ext.toml",
        "name = 'api'\n[lint.ignore]\npaths = '**'\n",
    );
    let out = f.apply(
        &f.scope(LintScopeKind::Repo, &["projects/api"]),
        vec![finding("x", Some("projects/api/a.md"))],
    );
    assert_eq!(out.ignored.len(), 1);
    assert_eq!(
        out.ignored[0].1,
        IgnoreRule {
            repo: "api".into(),
            root: f.root.join("projects/api"),
            glob: "**".into(),
            check: None,
            origin: None,
        }
    );
    assert_eq!(out.ignored[0].1.label(), "api [lint.ignore] paths = \"**\"");
    assert_eq!(out.diagnostics.len(), 1);
    assert!(out.diagnostics[0].message.contains("suppressed no finding"));
}

#[test]
fn workspace_bad_declarations_warn_and_never_suppress() {
    for (declaration, message) in [
        (
            "[lint]\nfoo = 1",
            "unknown key `lint.foo` — expected one of `ignore`, `scripts`",
        ),
        (
            "[lint.ignore]\nbar = 1",
            "unknown key `lint.ignore.bar` — expected one of `checks`, `paths`, `repo`, `repos`",
        ),
        (
            "[lint.ignore]\npaths = 1",
            "`lint.ignore.paths` must be a glob or a list of globs",
        ),
        (
            "[lint.ignore]\npaths = ''",
            "`lint.ignore.paths` contains an empty glob",
        ),
        (
            "[lint.ignore]\nrepos = ['ghost']",
            "`lint.ignore.repos` names `ghost`, which is not a declared project repository",
        ),
    ] {
        for local in [false, true] {
            let f = Fixture::new(if local { "" } else { declaration });
            if local {
                f.write(".winter/config.local.toml", declaration);
            }
            let original = finding("x", Some("projects/api/a.md"));
            let out = f.apply(
                &f.scope(LintScopeKind::Repo, &["projects/api"]),
                vec![original.clone()],
            );
            assert_eq!(out.kept, vec![original], "{declaration}");
            assert!(out.ignored.is_empty());
            assert_eq!(out.diagnostics.len(), 1, "{declaration}");
            diagnostic(
                &out.diagnostics[0],
                CheckStatus::Warn,
                ".winter/config.toml",
                WS_FIX,
            );
            assert_eq!(out.diagnostics[0].message, message);
        }
    }
}

#[test]
fn repository_diagnostics_are_not_suppressed_and_good_rules_survive_bad_globs() {
    let f = Fixture::new("");
    let scope = f.scope(LintScopeKind::Repo, &["projects/api"]);
    f.write(
        "projects/api/winter-ext.toml",
        "name = 'api'\n[lint.ignore]\nrepos = 'x'\npaths = ['[z-a]', '**']\n",
    );
    let out = f.apply(
        &scope,
        vec![finding("x", Some("projects/api/a.md")), finding("x", None)],
    );
    assert_eq!(out.ignored.len(), 1);
    assert_eq!(out.kept, vec![finding("x", None)]);
    assert_eq!(out.diagnostics.len(), 2);
    for d in &out.diagnostics {
        diagnostic(
            d,
            CheckStatus::Warn,
            "projects/api/winter-ext.toml",
            REPO_FIX,
        );
    }
    assert_eq!(
        out.diagnostics[0].message,
        "unknown key `lint.ignore.repos` — expected one of `checks`, `paths`"
    );
    assert!(
        out.diagnostics[1]
            .message
            .starts_with("unusable glob in api [lint.ignore] paths = \"[z-a]\" —")
    );
    f.write("projects/api/winter-ext.toml", "lint = 'x.sh'\n");
    let out = f.apply(&scope, vec![]);
    assert!(out.diagnostics.is_empty());
}

#[test]
fn unreadable_manifests_and_local_configuration_fail_without_rules() {
    for bytes in [&b"[broken"[..], &b"\xff"[..]] {
        let f = Fixture::new("");
        f.write("projects/api/winter-ext.toml", bytes);
        let original = finding("x", Some("projects/api/a.md"));
        let out = f.apply(
            &f.scope(LintScopeKind::Repo, &["projects/api"]),
            vec![original.clone()],
        );
        assert_eq!(out.kept, vec![original]);
        assert!(out.ignored.is_empty());
        assert_eq!(out.diagnostics.len(), 1);
        diagnostic(
            &out.diagnostics[0],
            CheckStatus::Fail,
            "projects/api/winter-ext.toml",
            REPO_FIX,
        );
        assert!(
            out.diagnostics[0]
                .message
                .starts_with("cannot read winter-ext.toml —")
        );
        assert!(
            !out.diagnostics[0]
                .message
                .contains(&*f.root.to_string_lossy())
        );
    }
    let f = Fixture::new("[lint.ignore]\npaths = '**'\n");
    f.write(".winter/config.local.toml", "[broken");
    let original = finding("x", Some("projects/api/a.md"));
    let out = f.apply(
        &f.scope(LintScopeKind::Repo, &["projects/api"]),
        vec![original.clone()],
    );
    assert_eq!(out.kept, vec![original]);
    assert!(out.ignored.is_empty());
    assert_eq!(out.diagnostics.len(), 1);
    diagnostic(
        &out.diagnostics[0],
        CheckStatus::Fail,
        ".winter/config.toml",
        WS_FIX,
    );
    assert!(
        out.diagnostics[0]
            .message
            .starts_with("cannot read .winter/config.local.toml —")
    );
    assert!(
        !out.diagnostics[0]
            .message
            .contains(&*f.root.to_string_lossy())
    );
}

#[test]
fn repository_manifest_discovery_stays_below_workspace_root() {
    let f = Fixture::new("");
    f.write(
        "winter-ext.toml",
        "name = 'root'\n[lint.ignore]\npaths = '**'\n",
    );
    let outside = f._tree.root().join("remotes/outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(
        outside.join("winter-ext.toml"),
        "name = 'outside'\n[lint.ignore]\npaths = '**'\n",
    )
    .unwrap();
    let root_finding = finding("x", Some("notes/a.md"));
    let outside_file = outside.join("a.md").to_string_lossy().into_owned();
    let outside_finding = finding("x", Some(&outside_file));
    let scope = LintScope {
        kind: LintScopeKind::All,
        paths: vec![f.root.join("notes"), outside],
    };
    let out = f.apply(&scope, vec![root_finding.clone(), outside_finding.clone()]);
    assert_eq!(out.kept, vec![root_finding, outside_finding]);
    assert!(out.ignored.is_empty());
    assert!(out.diagnostics.is_empty());
}

#[test]
fn merge_refusal_does_not_discard_repository_rules() {
    let f = Fixture::new("");
    f.write(
        ".winter/config.toml",
        format!("git = 1\n{CONFIG}\n[lint.ignore]\npaths = '**'\n"),
    );
    f.write(".winter/config.local.toml", "[git]\nbranch = 'main'\n");
    f.write(
        "projects/api/winter-ext.toml",
        "name = 'api'\n[lint.ignore]\npaths = 'repo/**'\n",
    );
    let repo = finding("x", Some("projects/api/repo/a.md"));
    let workspace = finding("x", Some("projects/api/other.md"));
    let out = f.apply(
        &f.scope(LintScopeKind::Repo, &["projects/api"]),
        vec![repo.clone(), workspace.clone()],
    );
    assert_eq!(out.kept, vec![workspace]);
    assert_eq!(out.ignored.len(), 1);
    assert_eq!(out.ignored[0].0, repo);
    assert_eq!(
        out.ignored[0].1.label(),
        "api [lint.ignore] paths = \"repo/**\""
    );
    assert_eq!(out.diagnostics.len(), 1);
    diagnostic(
        &out.diagnostics[0],
        CheckStatus::Fail,
        ".winter/config.toml",
        WS_FIX,
    );
}

#[test]
fn failed_repository_manifest_does_not_discard_workspace_rules() {
    let f = Fixture::new("[lint.ignore]\nrepos = ['api']\n");
    f.write("projects/api/winter-ext.toml", "[broken");
    let original = finding("x", Some("projects/api/a.md"));
    let out = f.apply(
        &f.scope(LintScopeKind::Repo, &["projects/api"]),
        vec![original.clone()],
    );
    assert!(out.kept.is_empty());
    assert_eq!(out.ignored.len(), 1);
    assert_eq!(out.ignored[0].0, original);
    assert_eq!(
        out.ignored[0].1.label(),
        "workspace [lint.ignore] repos = \"api\""
    );
    assert_eq!(out.diagnostics.len(), 1);
    diagnostic(
        &out.diagnostics[0],
        CheckStatus::Fail,
        "projects/api/winter-ext.toml",
        REPO_FIX,
    );
    assert!(
        out.diagnostics[0]
            .message
            .starts_with("cannot read winter-ext.toml —")
    );
}

#[test]
fn unusable_workspace_glob_uses_rule_root_manifest_provenance() {
    let f = Fixture::new("[lint.ignore]\npaths = '[z-a]'\n");
    let original = finding("x", Some("projects/api/a.md"));
    let out = f.apply(
        &f.scope(LintScopeKind::Repo, &["projects/api"]),
        vec![original.clone()],
    );
    assert_eq!(out.kept, vec![original]);
    assert!(out.ignored.is_empty());
    assert_eq!(out.diagnostics.len(), 1);
    diagnostic(
        &out.diagnostics[0],
        CheckStatus::Warn,
        "winter-ext.toml",
        REPO_FIX,
    );
    assert!(
        out.diagnostics[0]
            .message
            .starts_with("unusable glob in workspace [lint.ignore] paths = \"[z-a]\" —")
    );
}

#[test]
fn malformed_values_are_reported_in_key_order_and_valid_values_still_apply() {
    let f = Fixture::new(
        "[lint.ignore]\npaths = ['notes/**', 1, '']\n[lint.ignore.checks]\nz = 3\na = ['', 'docs/**']\n",
    );
    let ignored = finding("a", Some("docs/a.md"));
    let out = f.apply(
        &f.scope(LintScopeKind::All, &["docs"]),
        vec![ignored.clone()],
    );
    assert_eq!(out.ignored.len(), 1);
    assert_eq!(out.ignored[0].0, ignored);
    assert_eq!(
        out.diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .collect::<Vec<_>>(),
        [
            "`lint.ignore.paths` contains a non-glob entry integer 1",
            "`lint.ignore.paths` contains a non-glob entry string \"\"",
            "`lint.ignore.checks.a` contains a non-glob entry string \"\"",
            "`lint.ignore.checks.z` must be a glob or a list of globs",
            "stale ignore rule — workspace [lint.ignore] paths = \"notes/**\" matches no file in the repo",
        ]
    );
    for d in &out.diagnostics[..4] {
        diagnostic(d, CheckStatus::Warn, ".winter/config.toml", WS_FIX);
    }
}

#[test]
fn undeclared_repository_names_are_accepted_when_no_project_repositories_are_declared() {
    let f = Fixture::new("");
    f.write(".winter/config.toml", "[lint.ignore]\nrepos = ['api']\n");
    let original = finding("x", Some("projects/api/a.md"));
    let out = f.apply(
        &f.scope(LintScopeKind::Repo, &["projects/api"]),
        vec![original.clone()],
    );
    assert!(out.kept.is_empty());
    assert!(out.diagnostics.is_empty());
    assert_eq!(out.ignored.len(), 1);
    assert_eq!(out.ignored[0].0, original);
    assert_eq!(
        out.ignored[0].1.label(),
        "workspace [lint.ignore] repos = \"api\""
    );
}

#[test]
fn backslash_in_a_unix_filename_is_not_a_path_separator() {
    let f = Fixture::new("[lint.ignore]\npaths = 'notes/*'\n");
    let original = finding("x", Some("notes/a\\b.md"));
    let out = f.apply(
        &f.scope(LintScopeKind::All, &["notes"]),
        vec![original.clone()],
    );
    assert!(out.kept.is_empty());
    assert!(out.diagnostics.is_empty());
    assert_eq!(out.ignored.len(), 1);
    assert_eq!(out.ignored[0].0, original);
}

const STALE_FIX: &str =
    "Delete the rule. An ignore that suppresses nothing is a false claim about the repo.";

#[test]
fn stale_repository_rules_distinguish_missing_unused_and_suppressed() {
    let f = Fixture::new("");
    f.write("projects/api/fixtures/a.md", "a");
    let scope = f.scope(LintScopeKind::Repo, &["projects/api"]);
    for (rule, reason) in [
        ("old/**", "matches no file in the repo"),
        ("fixtures/**", "suppressed no finding"),
    ] {
        f.write(
            "projects/api/winter-ext.toml",
            format!("name = 'api'\n[lint.ignore]\npaths = '{rule}'\n"),
        );
        let out = f.apply(&scope, vec![]);
        assert_eq!(out.diagnostics.len(), 1);
        let d = &out.diagnostics[0];
        diagnostic(
            d,
            CheckStatus::Warn,
            "projects/api/winter-ext.toml",
            STALE_FIX,
        );
        assert_eq!(d.line, None);
        assert_eq!(
            d.message,
            format!("stale ignore rule — api [lint.ignore] paths = \"{rule}\" {reason}")
        );
    }
    for paths in ["'fixtures/**'", "['fixtures/**', 'fixtures/**']"] {
        f.write(
            "projects/api/winter-ext.toml",
            format!("name = 'api'\n[lint.ignore]\npaths = {paths}\n"),
        );
        let out = f.apply(
            &scope,
            vec![finding("x", Some("projects/api/fixtures/a.md"))],
        );
        assert_eq!(out.ignored.len(), 1);
        assert!(out.diagnostics.is_empty());
    }
    f.write(
        "projects/api/winter-ext.toml",
        "name = 'api'\n[lint.ignore]\npaths = ['fixtures/**', 'fixtures/**']\n",
    );
    assert_eq!(f.apply(&scope, vec![]).diagnostics.len(), 2);
}

#[test]
fn workspace_rule_only_warns_when_covered_content_is_in_scope() {
    let f = Fixture::new("");
    f.write(
        ".winter/config.local.toml",
        "[lint.ignore]\npaths = 'notes/**'\n",
    );
    f.write("notes/a.md", "a");
    assert!(
        f.apply(&f.scope(LintScopeKind::Repo, &["projects/web"]), vec![])
            .diagnostics
            .is_empty()
    );
    let out = f.apply(&f.scope(LintScopeKind::Changed, &["notes/a.md"]), vec![]);
    assert_eq!(out.diagnostics.len(), 1);
    diagnostic(
        &out.diagnostics[0],
        CheckStatus::Warn,
        ".winter/config.toml",
        STALE_FIX,
    );
    assert_eq!(
        out.diagnostics[0].message,
        "stale ignore rule — workspace [lint.ignore] paths = \"notes/**\" suppressed no finding"
    );
}

#[test]
fn walk_cache_is_reused_across_apply_calls() {
    let f = Fixture::new("");
    f.write(
        "projects/api/winter-ext.toml",
        "name = 'api'\n[lint.ignore]\npaths = 'old/**'\n",
    );
    let scope = f.scope(LintScopeKind::Repo, &["projects/api"]);
    let mut exemptions = Exemptions::new(&OsFiles, &f.root);
    let first = exemptions.apply(vec![], &scope);
    f.write("projects/api/old/x.md", "x");
    let second = exemptions.apply(vec![], &scope);
    for out in [first, second] {
        assert_eq!(out.diagnostics.len(), 1);
        assert!(
            out.diagnostics[0]
                .message
                .ends_with("matches no file in the repo")
        );
    }
    f.write(
        "projects/web/winter-ext.toml",
        "name = 'web'\n[lint.ignore]\npaths = 'old/**'\n",
    );
    f.write("projects/web/old/x.md", "x");
    let web = exemptions.apply(vec![], &f.scope(LintScopeKind::Repo, &["projects/web"]));
    assert_eq!(web.diagnostics.len(), 1);
    assert!(
        web.diagnostics[0]
            .message
            .ends_with("suppressed no finding")
    );
}

#[cfg(unix)]
#[test]
fn directory_symlink_is_recorded_but_not_followed() {
    let f = Fixture::new("");
    f.write(
        "projects/api/winter-ext.toml",
        "name = 'api'\n[lint.ignore]\npaths = ['loop', 'loop/winter-ext.toml']\n",
    );
    std::os::unix::fs::symlink(".", f.root.join("projects/api/loop")).unwrap();
    let out = f.apply(&f.scope(LintScopeKind::Repo, &["projects/api"]), vec![]);
    assert_eq!(out.diagnostics.len(), 2);
    assert!(
        out.diagnostics[0]
            .message
            .ends_with("suppressed no finding")
    );
    assert!(
        out.diagnostics[1]
            .message
            .ends_with("matches no file in the repo")
    );
}

#[test]
fn walk_does_not_enter_pruned_directories() {
    let f = Fixture::new("");
    f.write(
        "projects/api/winter-ext.toml",
        "name = 'api'\n[lint.ignore]\npaths = ['node_modules', 'node_modules/hidden.md']\n",
    );
    f.write("projects/api/node_modules/hidden.md", "hidden");
    let out = f.apply(&f.scope(LintScopeKind::Repo, &["projects/api"]), vec![]);
    assert_eq!(out.diagnostics.len(), 2);
    assert!(
        out.diagnostics[0]
            .message
            .ends_with("suppressed no finding")
    );
    assert!(
        out.diagnostics[1]
            .message
            .ends_with("matches no file in the repo")
    );
}

#[test]
fn walk_reaches_deep_directories() {
    let f = Fixture::new("");
    let nested = format!("{}/leaf.md", vec!["d"; 700].join("/"));
    f.write(
        "projects/api/winter-ext.toml",
        format!("name = 'api'\n[lint.ignore]\npaths = '{nested}'\n"),
    );
    f.write(&format!("projects/api/{nested}"), "leaf");
    let out = f.apply(&f.scope(LintScopeKind::Repo, &["projects/api"]), vec![]);
    assert_eq!(out.diagnostics.len(), 1);
    assert!(
        out.diagnostics[0]
            .message
            .ends_with("suppressed no finding")
    );
}
