//! The frontmatter name guard: a `SKILL.md` that sets `name` is refused, because the installed name is the
//! directory's.

use std::io;
use std::path::{Path, PathBuf};

use crate::files::ReadFiles;
use crate::harness::skills::source_skills;

#[derive(Debug)]
pub(crate) enum GuardError {
    /// The root could not be listed.
    Io(io::Error),
    /// A `SKILL.md` that is not UTF-8.
    NotUtf8 { path: PathBuf },
}

/// One message, `<dir>/SKILL.md sets `name: <value>``, for each skill of `root` whose frontmatter sets a name,
/// in [`source_skills`] order. YAML is not parsed: an indented `name:` inside a nested mapping counts.
pub(crate) fn name_offenders(
    files: &dyn ReadFiles,
    root: &Path,
) -> Result<Vec<String>, GuardError> {
    let skills = source_skills(files, root, "").map_err(GuardError::Io)?;
    let mut offenders = Vec::new();
    for skill in skills {
        let path = skill.dir.join("SKILL.md");
        let Ok(Some(bytes)) = files.read(&path) else {
            continue;
        };
        let text =
            String::from_utf8(bytes).map_err(|_| GuardError::NotUtf8 { path: path.clone() })?;
        if let Some(value) = name_value(&text) {
            offenders.push(format!("{} sets `name: {value}`", path.display()));
        }
    }
    Ok(offenders)
}

/// The value of the first non-empty `name:` line of the frontmatter of `text`, if it has frontmatter.
fn name_value(text: &str) -> Option<String> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    if !text.starts_with("---") {
        return None;
    }
    let mut lines = text.split('\n').skip(1);
    let closing = text
        .split('\n')
        .skip(1)
        .position(|line| line.trim() == "---")?;
    lines
        .by_ref()
        .take(closing)
        .filter_map(|line| {
            let line = line.trim();
            let value = line.strip_prefix("name:")?.trim();
            let value = ['"', '\'']
                .iter()
                .find_map(|quote| {
                    value
                        .strip_prefix(*quote)
                        .and_then(|rest| rest.strip_suffix(*quote))
                })
                .unwrap_or(value);
            (!value.is_empty()).then(|| value.to_owned())
        })
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::MemoryFiles;

    fn offenders(skill: &[u8]) -> Vec<String> {
        let files = MemoryFiles::default().with("/r/a/SKILL.md", skill);
        name_offenders(&files, Path::new("/r")).expect("guarded")
    }

    fn reported(value: &str) -> Vec<String> {
        vec![format!("/r/a/SKILL.md sets `name: {value}`")]
    }

    #[test]
    fn a_file_without_an_opening_line_has_no_offence() {
        assert!(offenders(b"name: x\n---\n").is_empty());
    }

    #[test]
    fn a_file_without_a_closing_line_has_no_offence() {
        assert!(offenders(b"---\nname: x\n").is_empty());
    }

    #[test]
    fn an_empty_name_is_no_offence() {
        assert!(offenders(b"---\nname:\nname: \"\"\n---\n").is_empty());
    }

    #[test]
    fn a_name_after_an_empty_one_is_reported() {
        assert_eq!(offenders(b"---\nname:\nname: y\n---\n"), reported("y"));
    }

    #[test]
    fn matching_quotes_are_removed() {
        assert_eq!(offenders(b"---\nname: \"x\"\n---\n"), reported("x"));
        assert_eq!(offenders(b"---\nname: 'x'\n---\n"), reported("x"));
    }

    #[test]
    fn mismatched_quotes_are_kept() {
        assert_eq!(offenders(b"---\nname: \"x'\n---\n"), reported("\"x'"));
    }

    #[test]
    fn an_indented_name_in_a_nested_mapping_is_reported() {
        assert_eq!(offenders(b"---\nmeta:\n  name: x\n---\n"), reported("x"));
    }

    #[test]
    fn crlf_is_read_as_lf() {
        assert_eq!(offenders(b"---\r\nname: x\r\n---\r\n"), reported("x"));
    }

    #[test]
    fn a_name_after_the_closing_line_is_no_offence() {
        assert!(offenders(b"---\ntitle: t\n---\nname: x\n").is_empty());
    }

    #[test]
    fn a_skill_that_cannot_be_read_is_skipped() {
        let files =
            MemoryFiles::default().failing("/r/a/SKILL.md", io::ErrorKind::PermissionDenied);
        assert!(
            name_offenders(&files, Path::new("/r"))
                .expect("guarded")
                .is_empty()
        );
    }

    #[test]
    fn a_skill_that_is_not_utf8_names_its_path() {
        let error = {
            let files = MemoryFiles::default().with("/r/a/SKILL.md", b"---\nname: \xff\n---\n");
            name_offenders(&files, Path::new("/r")).expect_err("not utf-8")
        };
        assert!(
            matches!(error, GuardError::NotUtf8 { path } if path == Path::new("/r/a/SKILL.md"))
        );
    }

    #[test]
    fn a_root_that_cannot_be_listed_is_io() {
        let files = MemoryFiles::default().failing_dir("/r", io::ErrorKind::PermissionDenied);
        let error = name_offenders(&files, Path::new("/r")).expect_err("not listed");
        assert!(matches!(error, GuardError::Io(_)));
    }

    #[test]
    fn offenders_come_in_source_skills_order() {
        let files = MemoryFiles::default()
            .with("/r/b/SKILL.md", b"---\nname: two\n---\n")
            .with("/r/a/SKILL.md", b"---\nname: one\n---\n");
        assert_eq!(
            name_offenders(&files, Path::new("/r")).expect("guarded"),
            [
                "/r/a/SKILL.md sets `name: one`",
                "/r/b/SKILL.md sets `name: two`"
            ]
        );
    }
}
