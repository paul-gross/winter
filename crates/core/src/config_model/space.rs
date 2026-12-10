//! The directory of an artifact kind, resolved from the `[space]` table. Pure: it computes a path and creates,
//! reads, and writes nothing.

use std::path::{Path, PathBuf};

use super::Space;
use crate::process::Homes;

/// The directory of the artifact kind `kind`: its own entry in `space.kinds`, or the kind's name, placed under
/// the space root, which is itself placed under `root`.
pub fn space_dir(space: &Space, root: &Path, homes: &Homes, kind: &str) -> PathBuf {
    let base = at(&space.root, root, homes);
    let own = space
        .kinds
        .iter()
        .find(|(name, _)| name == kind)
        .map_or(kind, |(_, dir)| dir.as_str());
    at(own, &base, homes)
}

/// `value` with a leading `~` or `~user` expanded; an absolute result stands, any other is joined onto `base`.
fn at(value: &str, base: &Path, homes: &Homes) -> PathBuf {
    let expanded = expand(value, homes);
    let path = expanded.as_deref().unwrap_or(Path::new(value));
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// The home a leading `~` names joined with what follows it, or `None` when `value` has no such prefix or the
/// home is unknown.
fn expand(value: &str, homes: &Homes) -> Option<PathBuf> {
    let rest = value.strip_prefix('~')?;
    let (name, tail) = rest.split_once('/').unwrap_or((rest, ""));
    let home = if name.is_empty() {
        homes.own.clone()?
    } else {
        (homes.user)(name)?
    };
    let tail = tail.trim_start_matches('/');
    Some(if tail.is_empty() {
        home
    } else {
        home.join(tail)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(name: &str) -> Option<PathBuf> {
        (name == "bob").then(|| PathBuf::from("/home/bob"))
    }

    fn homes() -> Homes {
        Homes {
            own: Some(PathBuf::from("/home/me")),
            user,
        }
    }

    fn space(root: &str, kinds: &[(&str, &str)]) -> Space {
        Space {
            root: root.to_string(),
            kinds: kinds
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    fn dir(space: &Space, homes: &Homes, kind: &str) -> PathBuf {
        space_dir(space, Path::new("/ws"), homes, kind)
    }

    #[test]
    fn the_default_root_and_no_override_give_the_kind_under_the_root() {
        let got = dir(&space(".winter", &[]), &homes(), "plans");

        assert_eq!(got, PathBuf::from("/ws/.winter/plans"));
    }

    #[test]
    fn a_relative_override_lands_under_the_space_root() {
        let got = dir(&space(".winter", &[("plans", "p/q")]), &homes(), "plans");

        assert_eq!(got, PathBuf::from("/ws/.winter/p/q"));
    }

    #[test]
    fn an_absolute_override_lands_under_itself() {
        let got = dir(&space(".winter", &[("plans", "/srv/x")]), &homes(), "plans");

        assert_eq!(got, PathBuf::from("/srv/x"));
    }

    #[test]
    fn an_absolute_or_home_root_moves_every_relative_kind_with_it() {
        let absolute = dir(&space("/srv/s", &[]), &homes(), "plans");
        let home = dir(&space("~/s", &[("notes", "n")]), &homes(), "notes");

        assert_eq!(absolute, PathBuf::from("/srv/s/plans"));
        assert_eq!(home, PathBuf::from("/home/me/s/n"));
    }

    #[test]
    fn a_lone_tilde_and_a_tilde_path_expand_from_the_own_home() {
        let lone = dir(&space(".winter", &[("plans", "~")]), &homes(), "plans");
        let path = dir(&space(".winter", &[("plans", "~/x")]), &homes(), "plans");

        assert_eq!(lone, PathBuf::from("/home/me"));
        assert_eq!(path, PathBuf::from("/home/me/x"));
    }

    #[test]
    fn leading_slashes_of_the_tail_drop_before_it_joins_the_home() {
        let own = dir(&space("~//art", &[]), &homes(), "scores");
        let named = dir(
            &space(".winter", &[("scores", "~bob//x")]),
            &homes(),
            "scores",
        );
        let bare = dir(&space(".winter", &[("scores", "~//")]), &homes(), "scores");

        assert_eq!(own, PathBuf::from("/home/me/art/scores"));
        assert_eq!(named, PathBuf::from("/home/bob/x"));
        assert_eq!(bare, PathBuf::from("/home/me"));
    }

    #[test]
    fn a_named_user_expands_through_the_user_lookup() {
        let got = dir(&space(".winter", &[("plans", "~bob/x")]), &homes(), "plans");

        assert_eq!(got, PathBuf::from("/home/bob/x"));
    }

    #[test]
    fn an_unknown_user_is_kept_as_written_and_read_as_relative() {
        let got = dir(
            &space(".winter", &[("plans", "~nobody/x")]),
            &homes(),
            "plans",
        );

        assert_eq!(got, PathBuf::from("/ws/.winter/~nobody/x"));
    }

    #[test]
    fn a_missing_own_home_keeps_a_lone_tilde_as_written() {
        let homes = Homes { own: None, user };

        let got = dir(&space(".winter", &[("plans", "~/x")]), &homes, "plans");

        assert_eq!(got, PathBuf::from("/ws/.winter/~/x"));
    }

    #[test]
    fn a_space_naming_directories_that_need_not_exist_returns_their_paths() {
        let space = space("gone", &[("plans", "absent")]);

        let got = dir(&space, &homes(), "plans");

        assert_eq!(got, PathBuf::from("/ws/gone/absent"));
    }
}
