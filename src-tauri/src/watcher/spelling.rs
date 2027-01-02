//! Comparing the path a watcher delivers with one Jotra holds, where the two
//! spell one name in two ways.
//!
//! A rename that changed only the case of a name leaves the old one in a tab.
//! And macOS names what was renamed, moved or deleted by the name that was
//! typed for it: `projects` for `Projects`, or every letter taken apart, as
//! Foundation types one.
//!
//! The rule is the platform's. macOS and Windows keep one file under both cases
//! of a name by default, which is how the write gate compares paths
//! ([`crate::security::paths_equal_for_authorization`]), and macOS under both
//! Unicode forms of it. Linux keeps two. A volume can differ from its platform,
//! so two paths this calls the same are one file only once the filesystem says
//! that one leads to the other.

use std::ffi::OsStr;
use std::path::{Components, Path};

use jotra_core::notes::links::name_key;

use crate::security::paths_equal_for_authorization;

/// Whether two resolved paths are spelled the same but for what the platform
/// ignores in a name.
pub fn is_same_path(a: &Path, b: &Path) -> bool {
    // From the end: most paths a watcher delivers share their folders with the
    // one they are compared with.
    let (mut left, mut right) = (a.components().rev(), b.components().rev());
    loop {
        match (left.next(), right.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) if is_same_name(a.as_os_str(), b.as_os_str()) => {}
            _ => return false,
        }
    }
}

/// Whether `path` is somewhere below `folder`, every name compared as
/// [`is_same_path`] compares them: a folder renamed to another case still
/// holds what was recorded under its old spelling.
pub fn is_below(folder: &Path, path: &Path) -> bool {
    past(folder, path).is_some_and(|mut rest| rest.next().is_some())
}

/// Whether `path` is `folder` or somewhere below it, compared as [`is_below`]
/// compares them.
pub fn is_at_or_below(folder: &Path, path: &Path) -> bool {
    past(folder, path).is_some()
}

/// What `path` has after `folder`, or `None` when it does not start with it.
fn past<'a>(folder: &Path, path: &'a Path) -> Option<Components<'a>> {
    let mut rest = path.components();
    for name in folder.components() {
        let held = rest.next()?;
        if !is_same_name(held.as_os_str(), name.as_os_str()) {
            return None;
        }
    }
    Some(rest)
}

/// Whether the platform takes two names for one. A name no string can spell is
/// compared byte for byte.
fn is_same_name(a: &OsStr, b: &OsStr) -> bool {
    a == b
        || match (a.to_str(), b.to_str()) {
            (Some(a), Some(b)) if cfg!(target_os = "macos") => name_key(a) == name_key(b),
            (Some(a), Some(b)) => paths_equal_for_authorization(a, b),
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether the platform's filesystem takes two cases of a name for one.
    const IGNORES_CASE: bool = cfg!(any(target_os = "macos", target_os = "windows"));

    #[test]
    fn a_path_is_below_every_folder_above_it_and_no_other() {
        let path = Path::new("/notes/Projects/2026/plan.md");

        for folder in ["/", "/notes", "/notes/Projects", "/notes/Projects/2026"] {
            assert!(is_below(Path::new(folder), path), "{folder}");
        }
        for folder in [
            "/notes/Projects/2026/plan.md",
            "/notes/Proj",
            "/notes/Projects/2026/plan.md/more",
            "/other/Projects/2026",
        ] {
            assert!(!is_below(Path::new(folder), path), "{folder}");
        }
        assert!(is_at_or_below(path, path));
        assert!(is_at_or_below(Path::new("/notes/Projects"), path));
        assert!(!is_at_or_below(path, Path::new("/notes/Projects")));
        assert!(!is_at_or_below(Path::new("/notes/Proj"), path));
    }

    #[test]
    fn names_that_differ_only_in_case_follow_the_platforms_rule() {
        assert_eq!(
            is_same_path(Path::new("/notes/Note.md"), Path::new("/notes/note.md")),
            IGNORES_CASE
        );
        assert_eq!(
            is_below(
                Path::new("/notes/projects"),
                Path::new("/notes/Projects/plan.md")
            ),
            IGNORES_CASE
        );
        assert!(!is_same_path(
            Path::new("/notes/note.md"),
            Path::new("/notes/notes.md")
        ));
    }

    #[test]
    fn names_that_differ_only_in_unicode_form_are_one_on_a_mac() {
        for (whole, apart) in [
            ("/notes/Caf\u{e9}", "/notes/Cafe\u{301}"),
            (
                "/notes/\u{623}\u{641}\u{643}\u{627}\u{631}",
                "/notes/\u{627}\u{654}\u{641}\u{643}\u{627}\u{631}",
            ),
        ] {
            let (whole, apart) = (Path::new(whole), Path::new(apart));
            let is_one = cfg!(target_os = "macos");
            assert_eq!(is_same_path(whole, apart), is_one, "{}", whole.display());
            assert_eq!(is_below(apart, &whole.join("plan.md")), is_one);
        }
        assert!(!is_same_path(
            Path::new("/notes/Caf\u{e9}"),
            Path::new("/notes/Cafe")
        ));
    }
}
