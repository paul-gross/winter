//! The OpenCode skill transform and the tree hash: what a copied skill holds, and how two trees are compared.
//!
//! The copy install and drift inspection compare trees with the same [`hash`], so the expected content of a
//! copy is defined once. Both read through [`ReadFiles`] alone and never write a file.

use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::files::ReadFiles;

/// The file of a skill whose frontmatter names it.
const SKILL_FILE: &str = "SKILL.md";

/// Why a tree could not be hashed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum TreeHashError {
    /// The `SKILL.md` that is transformed is not UTF-8.
    #[error("{} is not UTF-8", .0.display())]
    NotUtf8(PathBuf),
    /// A file could not be read, or a directory could not be listed.
    #[error("cannot read {}: {source}", path.display())]
    Unreadable {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// The text of a `SKILL.md` with its frontmatter naming the skill `name`, read with universal newlines.
pub(crate) fn transform(name: &str, text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    if !text.starts_with("---") {
        return format!("---\nname: {name}\n---\n\n{text}");
    }
    let mut lines: Vec<&str> = text.split('\n').collect();
    let Some(end) = lines
        .iter()
        .skip(1)
        .position(|line| line.trim() == "---")
        .map(|at| at + 1)
    else {
        return text;
    };
    let named = format!("name: {name}");
    match (1..end).find(|&at| lines[at].trim().starts_with("name:")) {
        Some(at) => lines[at] = &named,
        None => lines.insert(1, &named),
    }
    lines.join("\n")
}

/// The SHA-256, in lowercase hex, of every file of the tree at `root`, with links followed.
///
/// With a `name`, the top-level `SKILL.md` counts as its [`transform`]. An entry that is neither a file nor a
/// directory once links are followed is skipped.
pub(crate) fn hash(
    files: &dyn ReadFiles,
    root: &Path,
    name: Option<&str>,
) -> Result<String, TreeHashError> {
    let mut found = Vec::new();
    collect(files, root, "", name, &mut found)?;
    found.sort_by(|a, b| a.0.cmp(&b.0));

    let mut digest = Sha256::new();
    for (relative, bytes) in &found {
        digest.update(relative.as_bytes());
        digest.update([0]);
        digest.update(bytes.len().to_string().as_bytes());
        digest.update([0]);
        digest.update(bytes);
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Adds each file under `directory` to `found` with its `/`-separated path relative to the root.
fn collect(
    files: &dyn ReadFiles,
    directory: &Path,
    relative: &str,
    name: Option<&str>,
    found: &mut Vec<(String, Vec<u8>)>,
) -> Result<(), TreeHashError> {
    let unreadable = |path: &Path| {
        let path = path.to_path_buf();
        move |source| TreeHashError::Unreadable { path, source }
    };
    let entries = files.entries(directory).map_err(unreadable(directory))?;
    for entry in entries {
        let path = directory.join(&entry);
        let relative = format!("{relative}{}", entry.to_string_lossy());
        if files.is_dir(&path) {
            collect(files, &path, &format!("{relative}/"), name, found)?;
        } else if files.is_file(&path) {
            let bytes = files
                .read(&path)
                .map_err(unreadable(&path))?
                .ok_or_else(|| unreadable(&path)(io::ErrorKind::NotFound.into()))?;
            let bytes = match name {
                Some(name) if relative == SKILL_FILE => {
                    let text = String::from_utf8(bytes)
                        .map_err(|_| TreeHashError::NotUtf8(path.clone()))?;
                    transform(name, &text).into_bytes()
                }
                _ => bytes,
            };
            found.push((relative, bytes));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::files::MemoryFiles;

    use super::*;

    const ROOT: &str = "/skill";

    fn tree_hash(files: &MemoryFiles, name: Option<&str>) -> String {
        hash(files, Path::new(ROOT), name).expect("hashed")
    }

    #[test]
    fn a_missing_frontmatter_is_given_one_naming_the_skill() {
        assert_eq!(
            transform("kit-a", "# Title\n"),
            "---\nname: kit-a\n---\n\n# Title\n"
        );
    }

    #[test]
    fn an_unclosed_frontmatter_is_left_unchanged() {
        assert_eq!(
            transform("kit-a", "---\nname: a\nbody\n"),
            "---\nname: a\nbody\n"
        );
    }

    #[test]
    fn the_first_name_line_is_replaced_and_its_indentation_dropped() {
        assert_eq!(
            transform("kit-a", "---\nname: a\ndescription: d\n---\nbody\n"),
            "---\nname: kit-a\ndescription: d\n---\nbody\n"
        );
        assert_eq!(
            transform("kit-a", "---\n  name: a\nname: b\n---\n"),
            "---\nname: kit-a\nname: b\n---\n"
        );
    }

    #[test]
    fn a_frontmatter_without_a_name_gets_one_as_its_second_line() {
        assert_eq!(
            transform("kit-a", "---\ndescription: d\n---\nbody\n"),
            "---\nname: kit-a\ndescription: d\n---\nbody\n"
        );
    }

    #[test]
    fn a_crlf_input_is_transformed_to_lf_line_ends() {
        let out = transform("kit-a", "---\r\nname: a\r\n---\r\nbody\r\n");
        assert_eq!(out, "---\nname: kit-a\n---\nbody\n");
    }

    #[test]
    fn trees_with_the_same_files_hash_equal_whatever_the_creation_order() {
        let one = MemoryFiles::default()
            .with("/skill/a.md", b"a")
            .with("/skill/dir/b.md", b"b");
        let other = MemoryFiles::default()
            .with("/skill/dir/b.md", b"b")
            .with("/skill/a.md", b"a");
        assert_eq!(tree_hash(&one, None), tree_hash(&other, None));
    }

    #[test]
    fn a_changed_byte_a_renamed_file_or_an_added_empty_file_changes_the_hash() {
        let base = MemoryFiles::default().with("/skill/a.md", b"a");
        let expected = tree_hash(&base, None);
        let changed = MemoryFiles::default().with("/skill/a.md", b"b");
        let renamed = MemoryFiles::default().with("/skill/b.md", b"a");
        let added = MemoryFiles::default()
            .with("/skill/a.md", b"a")
            .with("/skill/empty", b"");
        for other in [changed, renamed, added] {
            assert_ne!(tree_hash(&other, None), expected);
        }
    }

    #[test]
    fn a_link_to_a_file_hashes_as_that_file() {
        let linked = MemoryFiles::default()
            .with("/elsewhere/real.md", b"a")
            .link("/skill/a.md", "/elsewhere/real.md");
        let plain = MemoryFiles::default().with("/skill/a.md", b"a");
        assert_eq!(tree_hash(&linked, None), tree_hash(&plain, None));
    }

    #[test]
    fn a_dangling_link_and_a_fifo_are_skipped() {
        let skipped = MemoryFiles::default()
            .with("/skill/a.md", b"a")
            .link("/skill/gone", "/nowhere")
            .unreadable("/skill/fifo", io::ErrorKind::PermissionDenied);
        let plain = MemoryFiles::default().with("/skill/a.md", b"a");
        assert_eq!(tree_hash(&skipped, None), tree_hash(&plain, None));
    }

    #[test]
    fn a_source_hashed_with_its_name_equals_a_copy_holding_the_transform() {
        let source = MemoryFiles::default()
            .with("/skill/SKILL.md", b"---\ndescription: d\n---\nbody\n")
            .with("/skill/x.md", b"x");
        let copy = MemoryFiles::default()
            .with(
                "/skill/SKILL.md",
                transform("kit-a", "---\ndescription: d\n---\nbody\n").as_bytes(),
            )
            .with("/skill/x.md", b"x");
        let unchanged = MemoryFiles::default()
            .with("/skill/SKILL.md", b"---\ndescription: d\n---\nbody\n")
            .with("/skill/x.md", b"x");
        assert_eq!(tree_hash(&source, Some("kit-a")), tree_hash(&copy, None));
        assert_ne!(
            tree_hash(&source, Some("kit-a")),
            tree_hash(&unchanged, None)
        );
    }

    #[test]
    fn a_crlf_copy_that_already_names_the_skill_never_hashes_equal_to_its_source() {
        let text = b"---\r\nname: kit-a\r\n---\r\nbody\r\n";
        let source = MemoryFiles::default().with("/skill/SKILL.md", text);
        let copy = MemoryFiles::default().with("/skill/SKILL.md", text);
        assert_ne!(tree_hash(&source, Some("kit-a")), tree_hash(&copy, None));
    }

    #[test]
    fn a_skill_file_that_is_not_utf8_fails_naming_it_when_transformed_and_hashes_its_bytes_otherwise()
     {
        let files = MemoryFiles::default().with("/skill/SKILL.md", &[0xff, 0xfe]);
        let error = hash(&files, Path::new(ROOT), Some("kit-a")).expect_err("not UTF-8");
        assert!(
            matches!(&error, TreeHashError::NotUtf8(path) if path == Path::new("/skill/SKILL.md")),
            "{error}"
        );
        assert!(hash(&files, Path::new(ROOT), None).is_ok());
    }

    #[test]
    fn a_file_that_cannot_be_read_and_a_directory_that_cannot_be_listed_fail_naming_them() {
        let file = MemoryFiles::default().failing("/skill/a.md", io::ErrorKind::PermissionDenied);
        let directory =
            MemoryFiles::default().failing_dir("/skill/sub", io::ErrorKind::PermissionDenied);
        for (files, named) in [(file, "/skill/a.md"), (directory, "/skill/sub")] {
            let error = hash(&files, Path::new(ROOT), None).expect_err("unreadable");
            assert!(
                matches!(&error, TreeHashError::Unreadable { path, .. } if path == Path::new(named)),
                "{error}"
            );
        }
    }
}
