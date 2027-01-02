//! The name a person types for a file outside the notes folder.
//!
//! In the notes folder a typed name becomes a title: cleaned until it survives
//! every platform and every link ([`super::rename_stem`]), but for the names
//! [`is_kept_as_typed`] leaves whole. Anywhere else the name belongs to the
//! project the file is part of, so it is taken as it was typed or refused with
//! the reason, and never changed.

use std::path::Path;

use super::{is_reserved_device_name, ILLEGAL_CHARS, NAME_IS_EMPTY};

/// The most bytes a file name holds on the filesystems Jotra runs on.
pub const MAX_FILE_NAME_BYTES: usize = 255;

/// Why a typed name cannot be a file's name, in the words a person reads.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FileNameRefusal {
    /// Nothing but spaces was typed.
    #[error("{}", NAME_IS_EMPTY)]
    Empty,
    /// `.` and `..` name folders.
    #[error("A file cannot be named \"{0}\".")]
    NamesAFolder(String),
    /// A slash would put the file in another folder.
    #[error("A file name cannot contain \"/\".")]
    HasSlash,
    /// A line break, a tab or another control character.
    #[error("A file name cannot contain line breaks or other hidden characters.")]
    HasControlCharacter,
    /// Over [`MAX_FILE_NAME_BYTES`].
    #[error("That name is too long.")]
    TooLong,
    /// A character Windows reads as something other than part of a name.
    #[error("Windows does not allow \"{0}\" in a file name.")]
    NotAllowedOnWindows(char),
    /// Windows drops a dot at the end of a name, so the file would get another.
    #[error("Windows does not allow a file name to end with a dot.")]
    EndsWithDotOnWindows,
    /// A device name, which opens the device whatever the folder.
    #[error("Windows keeps the name \"{0}\" for itself.")]
    ReservedOnWindows(String),
}

/// The whole file name `typed` stands for when renaming `current`, which is
/// outside the notes folder.
///
/// No character is changed: only the spaces around the name go. A name with no
/// extension keeps the file's own, so `engine` typed for `main.rs` is
/// `engine.rs` (ADR-041 section 2). Two such names are whole already: one that
/// starts with a dot, and the current name less its extension, which is
/// somebody taking the extension off.
///
/// `windows` adds what a file name cannot be on Windows.
///
/// # Errors
///
/// [`FileNameRefusal`], for a name that cannot be a file's on this platform.
pub fn typed_file_name(
    current: &Path,
    typed: &str,
    windows: bool,
) -> Result<String, FileNameRefusal> {
    let typed = typed.trim();
    refuse_as_typed(typed, windows)?;
    let name = match kept_extension(current, typed) {
        Some(extension) => format!("{typed}.{extension}"),
        None => typed.to_string(),
    };
    refuse_as_named(&name, windows)?;
    Ok(name)
}

/// Whether `typed` names `current`, a file in the notes folder, as it stands
/// instead of as a title: it is the name the file has already, or one dotfile's
/// name for another.
pub fn is_kept_as_typed(current: &Path, typed: &str) -> bool {
    let typed = typed.trim();
    current
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == typed || (name.starts_with('.') && typed.starts_with('.')))
}

/// The extension of `current` that `typed` goes on carrying, or `None` when the
/// name is whole as it was typed.
fn kept_extension<'a>(current: &'a Path, typed: &str) -> Option<&'a str> {
    let is_whole = typed.starts_with('.')
        || Path::new(typed).extension().is_some()
        || current.file_stem().is_some_and(|stem| stem == typed);
    match is_whole {
        true => None,
        false => current.extension()?.to_str(),
    }
}

/// Refuses a name for what was typed in it.
fn refuse_as_typed(typed: &str, windows: bool) -> Result<(), FileNameRefusal> {
    if typed.is_empty() {
        return Err(FileNameRefusal::Empty);
    }
    if typed == "." || typed == ".." {
        return Err(FileNameRefusal::NamesAFolder(typed.to_string()));
    }
    if typed.contains('/') {
        return Err(FileNameRefusal::HasSlash);
    }
    if typed.chars().any(char::is_control) {
        return Err(FileNameRefusal::HasControlCharacter);
    }
    match typed.chars().find(|c| ILLEGAL_CHARS.contains(c)) {
        Some(character) if windows => Err(FileNameRefusal::NotAllowedOnWindows(character)),
        _ => Ok(()),
    }
}

/// Refuses a name for what it is once it carries its extension.
fn refuse_as_named(name: &str, windows: bool) -> Result<(), FileNameRefusal> {
    if name.len() > MAX_FILE_NAME_BYTES {
        return Err(FileNameRefusal::TooLong);
    }
    if !windows {
        return Ok(());
    }
    if name.ends_with('.') {
        return Err(FileNameRefusal::EndsWithDotOnWindows);
    }
    // Windows reads `NUL.txt`, and `NUL .txt`, as the device too.
    let head = name.split('.').next().unwrap_or(name).trim_end();
    match is_reserved_device_name(head) {
        true => Err(FileNameRefusal::ReservedOnWindows(head.to_string())),
        false => Ok(()),
    }
}
