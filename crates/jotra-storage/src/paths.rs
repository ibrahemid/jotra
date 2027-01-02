//! The one spelling of a path every surface agrees on.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

/// Drops the `\\?\` prefix Windows canonicalisation adds.
///
/// `std::fs::canonicalize` answers in the verbatim form: `\\?\C:\notes\a.md`
/// for a drive path, `\\?\UNC\server\share\a.md` for a network share. Neither
/// is the spelling anything else in the app carries, and two surfaces keyed by
/// the two forms never match: the index would hold one and the file tree the
/// other, so a note carrying a tag would not be the note the tree draws.
///
/// The drive form reads as `C:\notes\a.md` and the share form as
/// `\\server\share\a.md` — in both cases the spelling that opens the file.
/// Anything else, including a name that merely begins with backslashes on a
/// filesystem that allows them, comes back untouched.
pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    let Some(rest) = text.strip_prefix(r"\\?\") else {
        return path;
    };
    if let Some(share) = rest.strip_prefix(r"UNC\") {
        return PathBuf::from(format!(r"\\{share}"));
    }
    if starts_with_drive(rest) {
        return PathBuf::from(rest);
    }
    path
}

/// The length up to which Windows takes a path as it is written. It stops at
/// 259 characters; a folder's path needs room for a temp file's name behind it.
const PLAIN_PATH_LIMIT: usize = 200;

/// `path` as a Windows call takes it that the standard library does not make.
///
/// A path over 259 characters needs the prefix there that
/// [`strip_verbatim_prefix`] drops. The standard library adds it for its own
/// calls; `tempfile` and the calls this crate makes itself do not.
pub(crate) fn for_a_direct_call(path: &Path) -> Cow<'_, Path> {
    if !cfg!(windows) || path.as_os_str().len() <= PLAIN_PATH_LIMIT {
        return Cow::Borrowed(path);
    }
    std::path::absolute(path)
        .ok()
        .and_then(|full| with_verbatim_prefix(full.to_str()?))
        .map_or(Cow::Borrowed(path), Cow::Owned)
}

/// The path [`strip_verbatim_prefix`] makes `text` of, or `None` when `text`
/// is no drive path and no share.
fn with_verbatim_prefix(text: &str) -> Option<PathBuf> {
    if text.starts_with(r"\\?\") || text.starts_with(r"\\.\") {
        return None;
    }
    if let Some(share) = text.strip_prefix(r"\\") {
        return Some(PathBuf::from(format!(r"\\?\UNC\{share}")));
    }
    starts_with_drive(text).then(|| PathBuf::from(format!(r"\\?\{text}")))
}

/// `path` relative to `root`, with forward slashes, or `None` when it is not
/// under the root.
///
/// Both sides drop the `\\?\` Windows canonicalisation adds before they are
/// compared ([`strip_verbatim_prefix`]). The two spellings arrive from
/// different places and rarely agree on their own: one side has been through
/// `canonicalize`, which keeps the verbatim form, and the other through an
/// index key or a folder the app stored as the person typed it, which does
/// not. Comparing the two as they come answers `None` on Windows for a file
/// plainly in the folder.
pub fn relative_slug(root: &Path, path: &Path) -> Option<String> {
    let root = strip_verbatim_prefix(root.to_path_buf());
    let path = strip_verbatim_prefix(path.to_path_buf());
    let relative = path.strip_prefix(&root).ok()?;
    Some(
        relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// The file `relative` names inside the folder at `root`, resolved on disk, or
/// `None` when the folder does not hold a file there.
///
/// `relative` has `/` between segments, the way a `jotra://` link spells it
/// (ADR-052). Each segment is joined on its own and the result resolved before
/// it is compared with the folder, so a symlink out of the folder, a `..` and a
/// segment that replaces the path all come back `None`, as do a folder and a
/// path that names nothing.
pub fn file_in_folder(root: &Path, relative: &str) -> Option<PathBuf> {
    let root = jotra_core::notes::containment::resolve_for_containment(root)?;
    let mut candidate = root.clone();
    for segment in relative.split('/') {
        candidate.push(segment);
    }
    jotra_core::notes::containment::resolve_inside(&root, &candidate)
        .filter(|file| file.is_file())
        .map(strip_verbatim_prefix)
}

/// The file name at the end of a path argument.
///
/// What a log line or a message takes when a note cannot be spelled relative
/// to the notes folder. A name says which note without saying where the folder
/// is.
pub fn file_name_only(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

/// `true` for `C:\…`, the only other shape canonicalisation answers with.
fn starts_with_drive(text: &str) -> bool {
    let mut chars = text.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prefix_goes_back_on_what_it_was_dropped_from() {
        for verbatim in [r"\\?\C:\Users\me\Jotra\a.md", r"\\?\UNC\server\share\a.md"] {
            let plain = strip_verbatim_prefix(PathBuf::from(verbatim));
            assert_eq!(
                with_verbatim_prefix(plain.to_str().unwrap()),
                Some(PathBuf::from(verbatim))
            );
        }
        for other in [r"\\?\C:\a.md", r"\\.\pipe\jotra", "/home/me/a.md", "a.md"] {
            assert_eq!(with_verbatim_prefix(other), None, "{other}");
        }
    }

    #[test]
    fn a_path_windows_takes_as_it_is_written_is_handed_on_as_it_is() {
        let short = Path::new("notes").join("a.md");
        assert_eq!(for_a_direct_call(&short), short.as_path());
    }

    #[cfg(windows)]
    #[test]
    fn a_path_over_the_limit_is_handed_on_with_the_prefix() {
        let name = "n".repeat(250);
        let verbatim = PathBuf::from(format!(r"\\?\C:\Users\me\{name}"));
        for long in [
            PathBuf::from(format!(r"C:\Users\me\{name}")),
            PathBuf::from(format!(r"C:/Users/me/../me/{name}")),
            verbatim.clone(),
        ] {
            assert_eq!(for_a_direct_call(&long), verbatim, "{long:?}");
        }
    }

    #[test]
    fn a_verbatim_drive_path_reads_as_the_drive_path() {
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\C:\Users\ibra\notes\Launch.md")),
            PathBuf::from(r"C:\Users\ibra\notes\Launch.md")
        );
    }

    #[test]
    fn a_verbatim_share_reads_as_the_share() {
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\notes\Launch.md")),
            PathBuf::from(r"\\server\share\notes\Launch.md")
        );
    }

    #[test]
    fn a_path_without_the_prefix_is_left_alone() {
        for path in [r"C:\notes\Launch.md", "/Users/ibra/notes/Launch.md"] {
            assert_eq!(
                strip_verbatim_prefix(PathBuf::from(path)),
                PathBuf::from(path)
            );
        }
    }

    #[test]
    fn a_name_beginning_with_the_prefix_but_naming_no_drive_is_left_alone() {
        let odd = PathBuf::from(r"\\?\notes");
        assert_eq!(strip_verbatim_prefix(odd.clone()), odd);
    }

    #[test]
    fn stripping_a_stripped_path_changes_nothing() {
        let once = strip_verbatim_prefix(PathBuf::from(r"\\?\C:\notes\Launch.md"));
        assert_eq!(strip_verbatim_prefix(once.clone()), once);
    }

    #[test]
    fn a_file_under_the_root_is_spelled_with_forward_slashes() {
        assert_eq!(
            relative_slug(Path::new("/notes"), Path::new("/notes/Projects/Launch.md")),
            Some("Projects/Launch.md".to_string())
        );
    }

    #[test]
    fn a_root_and_a_file_that_differ_only_in_punctuation_still_meet() {
        assert_eq!(
            relative_slug(Path::new("/notes/"), Path::new("/notes/./Launch.md")),
            Some("Launch.md".to_string())
        );
    }

    #[test]
    fn a_file_the_root_does_not_hold_has_no_slug() {
        assert_eq!(
            relative_slug(Path::new("/notes"), Path::new("/elsewhere/Launch.md")),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_verbatim_root_and_a_plain_file_are_the_same_folder() {
        // What Windows hands the two sides: one path came back from
        // `canonicalize` with the prefix, the other was stripped of it.
        assert_eq!(
            relative_slug(
                Path::new(r"\\?\C:\notes"),
                Path::new(r"C:\notes\Projects\Launch.md")
            ),
            Some("Projects/Launch.md".to_string())
        );
        assert_eq!(
            relative_slug(
                Path::new(r"C:\notes"),
                Path::new(r"\\?\C:\notes\Projects\Launch.md")
            ),
            Some("Projects/Launch.md".to_string())
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_verbatim_share_and_a_plain_file_are_the_same_folder() {
        assert_eq!(
            relative_slug(
                Path::new(r"\\?\UNC\server\share\notes"),
                Path::new(r"\\server\share\notes\Launch.md")
            ),
            Some("Launch.md".to_string())
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_root_and_a_file_that_separate_their_names_differently_still_meet() {
        assert_eq!(
            relative_slug(
                Path::new(r"C:\notes"),
                Path::new("C:/notes/Projects/Launch.md")
            ),
            Some("Projects/Launch.md".to_string())
        );
    }

    #[test]
    fn a_name_is_what_is_left_of_a_path_that_names_no_folder() {
        assert_eq!(file_name_only("/notes/Ideas/Launch.md"), "Launch.md");
        assert_eq!(file_name_only("Launch.md"), "Launch.md");
        assert_eq!(file_name_only(".."), "..");
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_path_is_named_by_its_last_segment() {
        assert_eq!(file_name_only(r"\\?\C:\notes\Ideas\Launch.md"), "Launch.md");
    }
}
