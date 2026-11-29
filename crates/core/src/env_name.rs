//! The rule a name that addresses a feature environment passes, and the names the loaded configuration
//! reserves. Nothing here reads a file or starts git, so a refusal comes before any git call or write.
//!
//! A name that passes is one directory directly under the workspace root.

use std::path::{Component, Path};

use unicode_normalization::UnicodeNormalization;

use crate::config_model::WorkspaceConfig;
use crate::termination::{BranchFault, EnvNameError, ReservedLocation};
use crate::workspace_files::{PROJECTS_DIR, standalone_location};

/// The name of the workspace service scope.
pub(crate) const WORKSPACE_SCOPE: &str = "workspace";

/// The standalone locations whose first component no environment may take. `workspace` and `projects` are
/// reserved whatever this holds.
pub struct Reserved {
    /// Each standalone's name and its location relative to the workspace root, in the order they are loaded.
    pub standalones: Vec<(String, String)>,
}

impl Reserved {
    pub fn of(config: &WorkspaceConfig) -> Self {
        let standalones = config
            .standalone_repositories
            .iter()
            .map(|standalone| {
                let name = &standalone.common.name;
                let location = standalone_location(Path::new(""), name, &standalone.path);
                (name.clone(), location.to_string_lossy().into_owned())
            })
            .collect();
        Self { standalones }
    }

    /// What `name` would collide with: the first of the workspace scope, the source checkouts, and the
    /// standalones whose folded form is that of `name`.
    fn collision(&self, name: &str) -> Option<ReservedLocation> {
        let folded = fold(name);
        if folded == fold(WORKSPACE_SCOPE) {
            return Some(ReservedLocation::Workspace);
        }
        if folded == fold(PROJECTS_DIR) {
            return Some(ReservedLocation::Projects);
        }
        self.standalones
            .iter()
            .find(|(_, path)| first_component(path).is_some_and(|first| fold(first) == folded))
            .map(|(name, path)| ReservedLocation::Standalone {
                name: name.clone(),
                path: path.clone(),
            })
    }
}

/// Whether `name` can address a feature environment. The tests run in a fixed order and the first that fails
/// is the error.
pub fn check(name: &str, reserved: &Reserved) -> Result<(), EnvNameError> {
    if name.is_empty() {
        return Err(EnvNameError::Empty);
    }
    let owned = || name.to_owned();
    if name.contains('/') {
        return Err(EnvNameError::NotOneComponent { name: owned() });
    }
    if name.starts_with('.') {
        return Err(EnvNameError::LeadingDot { name: owned() });
    }
    if let Some(fault) = branch_fault(name) {
        return Err(EnvNameError::NotABranchName {
            name: owned(),
            fault,
        });
    }
    match reserved.collision(name) {
        Some(location) => Err(EnvNameError::Reserved {
            name: owned(),
            location,
        }),
        None => Ok(()),
    }
}

/// The first reason `name`, a branch of any number of components, is no branch name, as
/// `git check-ref-format --branch` and `@` have it. Unlike an environment name, it may hold `/`.
pub(crate) fn feature_branch_fault(name: &str) -> Option<BranchFault> {
    if name.is_empty() {
        Some(BranchFault::Empty)
    } else if name.split('/').any(str::is_empty) {
        Some(BranchFault::EmptyComponent)
    } else if name.split('/').any(|component| component.starts_with('.')) {
        Some(BranchFault::LeadingDot)
    } else if name
        .split('/')
        .rev()
        .skip(1)
        .any(|component| component.ends_with(".lock"))
    {
        Some(BranchFault::LockComponent)
    } else {
        branch_fault(name)
    }
}

/// The first reason `name`, one component that does not start with `.`, is no branch name: what
/// `git check-ref-format --branch` refuses, and `@`.
///
/// git accepts `@` there, since its rule against that name applies to a full ref name alone. It is refused
/// here because git reads a bare `@` as `HEAD` where a revision is expected.
fn branch_fault(name: &str) -> Option<BranchFault> {
    if name.contains("..") {
        Some(BranchFault::DoubleDot)
    } else if let Some(c) = name.chars().find(|&c| is_forbidden(c)) {
        Some(BranchFault::Forbidden { c })
    } else if name.contains("@{") {
        Some(BranchFault::AtBrace)
    } else if name == "@" {
        Some(BranchFault::LoneAt)
    } else if name.ends_with('.') {
        Some(BranchFault::TrailingDot)
    } else if name.ends_with(".lock") {
        Some(BranchFault::LockSuffix)
    } else if name.starts_with('-') {
        Some(BranchFault::LeadingDash)
    } else if name == "HEAD" {
        Some(BranchFault::Head)
    } else {
        None
    }
}

/// A control character of ASCII, a space, or a character git gives a meaning in a revision or a pattern.
fn is_forbidden(c: char) -> bool {
    c.is_ascii_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
}

/// The first component of a location relative to the root; none for a location that does not start below it.
fn first_component(location: &str) -> Option<&str> {
    match Path::new(location)
        .components()
        .find(|component| *component != Component::CurDir)?
    {
        Component::Normal(first) => first.to_str(),
        _ => None,
    }
}

/// The full case folding of the NFC normalisation of `name`: the default volume of macOS ignores case and
/// normalisation, so names that fold alike can be one directory. Every platform folds, so the rule stays pure.
fn fold(name: &str) -> String {
    caseless::default_case_fold_str(&name.nfc().collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::MemoryFiles;

    fn reserved_of(config: &str) -> Reserved {
        let files = MemoryFiles::default().with("/ws/.winter/config.toml", config.as_bytes());
        let workspace = crate::config_load::load(&files, Path::new("/ws")).expect("a workspace");
        Reserved::of(&workspace.config)
    }

    fn none() -> Reserved {
        Reserved {
            standalones: Vec::new(),
        }
    }

    fn standalone(name: &str, path: &str) -> Reserved {
        Reserved {
            standalones: vec![(name.to_owned(), path.to_owned())],
        }
    }

    fn collision(name: &str, reserved: &Reserved) -> ReservedLocation {
        match check(name, reserved) {
            Err(EnvNameError::Reserved {
                name: refused,
                location,
            }) => {
                assert_eq!(refused, name);
                location
            }
            other => panic!("{name:?} is not refused as reserved: {other:?}"),
        }
    }

    fn fault(name: &str) -> BranchFault {
        match check(name, &none()) {
            Err(EnvNameError::NotABranchName {
                name: refused,
                fault,
            }) => {
                assert_eq!(refused, name);
                fault
            }
            other => panic!("{name:?} is not refused as no branch name: {other:?}"),
        }
    }

    #[test]
    fn a_feature_branch_may_hold_slashes_and_each_component_is_checked() {
        for name in ["main", "feat/x", "a./b", "feat/@", "refs/heads/x"] {
            assert_eq!(feature_branch_fault(name), None, "{name:?}");
        }
        for (name, fault) in [
            ("", BranchFault::Empty),
            ("/x", BranchFault::EmptyComponent),
            ("x/", BranchFault::EmptyComponent),
            ("a//b", BranchFault::EmptyComponent),
            (".x", BranchFault::LeadingDot),
            ("a/.b", BranchFault::LeadingDot),
            ("a.lock/b", BranchFault::LockComponent),
            ("a/b.lock", BranchFault::LockSuffix),
            ("feat/x~1", BranchFault::Forbidden { c: '~' }),
            ("bad name..x", BranchFault::DoubleDot),
            ("@", BranchFault::LoneAt),
            ("x@{1}", BranchFault::AtBrace),
            ("-x", BranchFault::LeadingDash),
            ("HEAD", BranchFault::Head),
        ] {
            assert_eq!(feature_branch_fault(name), Some(fault), "{name:?}");
        }
    }

    #[test]
    fn an_empty_name_is_refused_as_empty() {
        assert!(matches!(check("", &none()), Err(EnvNameError::Empty)));
    }

    #[test]
    fn a_name_with_a_slash_is_refused_before_any_later_test() {
        for name in ["a/b", "./b", "a b/c", "projects/"] {
            let answer = check(name, &none());
            assert!(
                matches!(&answer, Err(EnvNameError::NotOneComponent { name: n }) if n == name),
                "{name:?}: {answer:?}"
            );
        }
    }

    #[test]
    fn a_name_with_a_leading_dot_is_refused_before_any_later_test() {
        let reserved = standalone("context", ".winter/ext/context");
        for name in [".", "..", ".hidden", ".winter", ".a b", ".x.lock"] {
            let answer = check(name, &reserved);
            assert!(
                matches!(&answer, Err(EnvNameError::LeadingDot { name: n }) if n == name),
                "{name:?}: {answer:?}"
            );
        }
    }

    #[test]
    fn each_branch_fault_is_answered_for_a_name_that_holds_it() {
        let cases = [
            ("a..b", BranchFault::DoubleDot),
            ("a b", BranchFault::Forbidden { c: ' ' }),
            ("a@{b", BranchFault::AtBrace),
            ("@", BranchFault::LoneAt),
            ("a.", BranchFault::TrailingDot),
            ("a.lock", BranchFault::LockSuffix),
            ("-a", BranchFault::LeadingDash),
            ("HEAD", BranchFault::Head),
        ];
        for (name, expected) in cases {
            assert_eq!(fault(name), expected, "{name:?}");
        }
    }

    #[test]
    fn every_ascii_control_character_and_listed_character_is_forbidden() {
        let controls = (0..0x20).chain([0x7f]).map(char::from);
        for c in controls.chain(" ~^:?*[\\".chars()) {
            assert_eq!(fault(&format!("a{c}b")), BranchFault::Forbidden { c });
        }
    }

    #[test]
    fn a_name_holding_two_faults_answers_the_earlier_one() {
        let cases = [
            ("a ..b", BranchFault::DoubleDot),
            ("@{ ", BranchFault::Forbidden { c: ' ' }),
            ("a@{.", BranchFault::AtBrace),
            ("-@{", BranchFault::AtBrace),
            ("-a.", BranchFault::TrailingDot),
            ("-a.lock", BranchFault::LockSuffix),
            ("a~^", BranchFault::Forbidden { c: '~' }),
        ];
        for (name, expected) in cases {
            assert_eq!(fault(name), expected, "{name:?}");
        }
    }

    #[test]
    fn a_name_that_is_no_branch_name_is_refused_before_it_is_held_against_the_reserved_names() {
        let reserved = standalone("kit", "my lib/kit");

        assert!(matches!(
            check("my lib", &reserved),
            Err(EnvNameError::NotABranchName {
                fault: BranchFault::Forbidden { c: ' ' },
                ..
            })
        ));
    }

    #[test]
    fn ordinary_and_non_ascii_names_pass() {
        let reserved = standalone("tools", "ext/tools");
        for name in [
            "alpha",
            "feature-1",
            "héllo",
            "Ωμέγα",
            "環境",
            "a\u{85}b",
            "tools",
            "workspaces",
        ] {
            let answer = check(name, &reserved);
            assert!(answer.is_ok(), "{name:?}: {answer:?}");
        }
    }

    #[test]
    fn the_workspace_scope_and_the_source_checkouts_are_reserved_in_any_case() {
        for name in ["workspace", "WORKSPACE", "wor\u{212a}space"] {
            assert_eq!(collision(name, &none()), ReservedLocation::Workspace);
        }
        for name in ["projects", "Projects", "project\u{17f}"] {
            assert_eq!(collision(name, &none()), ReservedLocation::Projects);
        }
    }

    #[test]
    fn a_standalone_reserves_the_first_component_of_its_path() {
        let reserved = reserved_of(
            "[[standalone_repository]]\nname = \"kit\"\npath = \"ext/tools\"\n\n\
             [[standalone_repository]]\nname = \"notes\"\n",
        );
        let kit = ReservedLocation::Standalone {
            name: "kit".to_owned(),
            path: "ext/tools".to_owned(),
        };

        assert_eq!(collision("ext", &reserved), kit);
        assert_eq!(collision("EXT", &reserved), kit);
        assert_eq!(
            collision("Notes", &reserved),
            ReservedLocation::Standalone {
                name: "notes".to_owned(),
                path: "notes".to_owned(),
            }
        );
        for name in ["tools", "kit"] {
            assert!(check(name, &reserved).is_ok(), "{name:?}");
        }
    }

    #[test]
    fn a_standalone_without_a_name_reserves_the_name_its_url_gives() {
        let reserved =
            reserved_of("[[standalone_repository]]\nurl = \"https://fixture.invalid/kit.git\"\n");

        assert!(matches!(
            collision("kit", &reserved),
            ReservedLocation::Standalone { .. }
        ));
    }

    #[test]
    fn a_path_written_with_a_leading_dot_part_reserves_the_directory_it_names() {
        let reserved =
            reserved_of("[[standalone_repository]]\nname = \"kit\"\npath = \"./ext//k\"\n");

        assert!(matches!(
            collision("ext", &reserved),
            ReservedLocation::Standalone { .. }
        ));
    }

    #[test]
    fn another_normalisation_of_a_standalone_component_is_reserved() {
        let (composed, decomposed) = ("caf\u{e9}", "cafe\u{301}");
        for (declared, name) in [(composed, decomposed), (decomposed, composed)] {
            let path = format!("{declared}/kit");
            let reserved = standalone("kit", &path);

            assert_eq!(
                collision(name, &reserved),
                ReservedLocation::Standalone {
                    name: "kit".to_owned(),
                    path,
                }
            );
        }
    }

    #[test]
    fn folding_is_full_case_folding() {
        let reserved = standalone("street", "stra\u{df}e");

        assert!(matches!(
            collision("STRASSE", &reserved),
            ReservedLocation::Standalone { .. }
        ));
    }
}
