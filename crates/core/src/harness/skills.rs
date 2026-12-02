//! The reads every skill pass starts with: where an extension's source skills are, and which they are.

use std::io;
use std::path::{Path, PathBuf};

use crate::files::ReadFiles;
use crate::termination::{ConfigValue, ValueType};

/// One skill of a source skills directory and the name it is installed under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceSkill {
    pub dir: PathBuf,
    pub installed: String,
}

/// The skills of `root`, sorted by entry name: each entry that is a directory, links followed, holding a file
/// `SKILL.md`. A skill is installed as `prefix` when its entry is named `prefix`, else as `<prefix>-<entry>`.
pub(crate) fn source_skills(
    files: &dyn ReadFiles,
    root: &Path,
    prefix: &str,
) -> io::Result<Vec<SourceSkill>> {
    let mut entries = files.entries(root)?;
    entries.sort();
    Ok(entries
        .into_iter()
        .filter_map(|entry| {
            let dir = root.join(&entry);
            if !files.is_dir(&dir) || !files.is_file(&dir.join("SKILL.md")) {
                return None;
            }
            let name = entry.to_string_lossy();
            let installed = if name == prefix {
                prefix.to_owned()
            } else {
                format!("{prefix}-{name}")
            };
            Some(SourceSkill { dir, installed })
        })
        .collect())
}

/// The source skills directory of an extension: the first candidate that is a directory under `source`, links
/// followed. The candidate is `declared` as written, else `skills` and then `.claude/skills`. A `declared` that
/// is not a string is the type found, and no candidate is tried.
pub(crate) fn skills_root(
    files: &dyn ReadFiles,
    source: &Path,
    declared: Option<&Result<String, ConfigValue>>,
) -> Result<Option<PathBuf>, ValueType> {
    let candidates: Vec<&str> = match declared {
        Some(Ok(own)) => vec![own.as_str()],
        Some(Err(value)) => return Err(value.found),
        None => vec!["skills", ".claude/skills"],
    };
    Ok(candidates
        .into_iter()
        .map(|candidate| source.join(candidate))
        .find(|path| files.is_dir(path)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::MemoryFiles;

    fn installed(skills: &[SourceSkill]) -> Vec<&str> {
        skills.iter().map(|s| s.installed.as_str()).collect()
    }

    #[test]
    fn skills_are_the_directories_holding_a_skill_file_sorted_and_named_by_prefix() {
        let files = MemoryFiles::default()
            .with("/r/b/SKILL.md", b"")
            .with("/r/a/SKILL.md", b"")
            .with("/r/kit/SKILL.md", b"")
            .with("/r/c", b"")
            .dir("/r/d")
            .with("/elsewhere/e/SKILL.md", b"")
            .link("/r/e", "../elsewhere/e");
        let skills = source_skills(&files, Path::new("/r"), "kit").expect("listed");
        assert_eq!(installed(&skills), ["kit-a", "kit-b", "kit-e", "kit"]);
        assert_eq!(skills[0].dir, Path::new("/r/a"));
    }

    #[test]
    fn a_root_that_cannot_be_listed_is_the_io_error() {
        let files = MemoryFiles::default().failing_dir("/r", io::ErrorKind::PermissionDenied);
        let error = source_skills(&files, Path::new("/r"), "kit").expect_err("not listed");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    fn declared(value: &str) -> Result<String, ConfigValue> {
        Ok(value.to_owned())
    }

    #[test]
    fn the_skills_directory_wins_over_the_claude_one() {
        let files = MemoryFiles::default()
            .dir("/s/skills")
            .dir("/s/.claude/skills");
        let root = skills_root(&files, Path::new("/s"), None);
        assert_eq!(root, Ok(Some(PathBuf::from("/s/skills"))));
    }

    #[test]
    fn the_claude_skills_directory_is_the_fallback() {
        let files = MemoryFiles::default().dir("/s/.claude/skills");
        let root = skills_root(&files, Path::new("/s"), None);
        assert_eq!(root, Ok(Some(PathBuf::from("/s/.claude/skills"))));
    }

    #[test]
    fn a_declared_directory_that_is_absent_tries_no_default() {
        let files = MemoryFiles::default().dir("/s/skills");
        let own = declared("own");
        assert_eq!(skills_root(&files, Path::new("/s"), Some(&own)), Ok(None));
    }

    #[test]
    fn a_declared_directory_is_used_as_written() {
        let files = MemoryFiles::default().dir("/s/own").dir("/s/skills");
        let own = declared("own");
        assert_eq!(
            skills_root(&files, Path::new("/s"), Some(&own)),
            Ok(Some(PathBuf::from("/s/own")))
        );
    }

    #[test]
    fn a_link_to_a_directory_is_followed() {
        let files = MemoryFiles::default()
            .dir("/s/real")
            .link("/s/skills", "real");
        assert_eq!(
            skills_root(&files, Path::new("/s"), None),
            Ok(Some(PathBuf::from("/s/skills")))
        );
    }

    #[test]
    fn no_directory_is_none() {
        let files = MemoryFiles::default().with("/s/skills", b"a file");
        assert_eq!(skills_root(&files, Path::new("/s"), None), Ok(None));
    }

    #[test]
    fn a_declared_value_that_is_not_a_string_is_its_type() {
        let files = MemoryFiles::default().dir("/s/skills");
        let own = Err(ConfigValue {
            text: "3".to_owned(),
            found: ValueType::Integer,
        });
        assert_eq!(
            skills_root(&files, Path::new("/s"), Some(&own)),
            Err(ValueType::Integer)
        );
    }
}
