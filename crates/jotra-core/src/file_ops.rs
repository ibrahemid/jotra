//! Pure file helpers: the open tiers and their classification, launch
//! argument paths, filename extraction, and hex-dump generation.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::errors::{JotraError, JotraResult};

/// Files up to this size get the full feature set.
pub const THRESHOLD_NORMAL_BYTES: u64 = 5 * 1024 * 1024;

/// Files up to this size open in large-file mode (syntax / typography / wrap
/// disabled, FTS skipped).
pub const THRESHOLD_LARGE_BYTES: u64 = 50 * 1024 * 1024;

/// Files up to this size open in large-file mode after a confirm dialog.
/// Files above this are refused outright.
pub const THRESHOLD_MAX_BYTES: u64 = 500 * 1024 * 1024;

/// How many bytes to read when sniffing for NUL bytes (binary heuristic).
pub const BINARY_CHECK_BYTES: usize = 8192;

/// How many bytes of a binary file are hex-dumped. Content beyond this
/// limit is replaced with a truncation notice.
pub const HEX_DUMP_MAX_BYTES: usize = 10 * 1024 * 1024;

/// The autosave debounce in milliseconds for large-file buffers.
pub const LARGE_FILE_AUTOSAVE_DEBOUNCE_MS: u64 = 2000;

/// The code a [`FileOpenMode::Refused`] reason leads with when the file is
/// over [`THRESHOLD_MAX_BYTES`].
///
/// The code is the contract, as with the read and save codes: the frontend
/// words the refusal from it and the open answer's `size_bytes`, and the text
/// after the code is for logs.
pub const ERR_OPEN_TOO_LARGE: &str = "ERR_OPEN_TOO_LARGE";

/// How the file should be opened, determined by size and binary content.
///
/// Returned by [`classify_file`] and [`classify_path`]. The frontend uses
/// this to configure the editor mode and, for [`FileOpenMode::LargeFileConfirm`],
/// to ask before anything reads the file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind")]
pub enum FileOpenMode {
    /// Full feature set. ≤ [`THRESHOLD_NORMAL_BYTES`].
    Normal,
    /// Syntax, typography, and line-wrap disabled. Not FTS-indexed.
    /// `(THRESHOLD_NORMAL_BYTES, THRESHOLD_LARGE_BYTES]`.
    LargeFile,
    /// Same restrictions as [`FileOpenMode::LargeFile`], asked about before
    /// anything reads the file. `(THRESHOLD_LARGE_BYTES, THRESHOLD_MAX_BYTES]`.
    ///
    /// An open answers with this mode, the size and no row; the frontend
    /// states the size, and the read happens only through the confirmed open.
    /// A file of this size that is open is [`FileOpenMode::LargeFile`]
    /// ([`FileOpenMode::once_open`]).
    LargeFileConfirm,
    /// NUL byte found in first [`BINARY_CHECK_BYTES`], which declare no text
    /// encoding ([`is_binary_bytes`]). Opens as read-only hex dump. Never
    /// FTS-indexed, never journaled, never saved back.
    Binary,
    /// File exceeds [`THRESHOLD_MAX_BYTES`]. Nothing is read and no row is
    /// made.
    Refused {
        /// Why, as a code followed by text for logs
        /// ([`ERR_OPEN_TOO_LARGE`]).
        reason: String,
    },
    /// The file is a sync placeholder: its bytes are not on this machine.
    /// Nothing was read and no buffer exists yet. The frontend asks for the
    /// download and opens the note again once the bytes arrive.
    ///
    /// Never produced by [`classify_file`] or [`classify_path`], which answer
    /// from size and content: the state is a stat away from the file, and the
    /// open path reads it before it classifies anything.
    NotDownloaded {
        /// Canonical path of the file to download.
        path: String,
        /// The sync provider's name as the user knows it, when it is known.
        provider: Option<String>,
    },
}

impl FileOpenMode {
    /// The mode a file is shown in once it is open.
    ///
    /// The confirm tier is a question asked before the read, so a file of that
    /// size that has been opened is a large file. Every other mode is already
    /// what an open file is shown as.
    pub fn once_open(self) -> FileOpenMode {
        match self {
            FileOpenMode::LargeFileConfirm => FileOpenMode::LargeFile,
            other => other,
        }
    }
}

/// The result of classifying a path without reading its full content.
///
/// Returned by [`classify_path`]; contains both the mode decision and the
/// size so callers do not need a second `metadata()` call.
#[derive(Debug)]
pub struct FileClassification {
    /// How the file should be opened.
    pub mode: FileOpenMode,
    /// File size in bytes.
    pub size_bytes: u64,
}

/// Classifies a file by size and binary-sniff without reading its content.
///
/// Returns [`JotraError::Io`] when the path does not exist, is not a regular
/// file, or cannot be read for the binary sniff.
pub fn classify_path(path: &Path) -> JotraResult<FileClassification> {
    if !path.exists() {
        return Err(JotraError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("file not found: {}", path.display()),
        )));
    }
    if !path.is_file() {
        return Err(JotraError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("not a file: {}", path.display()),
        )));
    }

    let meta = std::fs::metadata(path)?;
    let size_bytes = meta.len();

    if size_bytes > THRESHOLD_MAX_BYTES {
        return Ok(FileClassification {
            mode: classify_size(size_bytes, false),
            size_bytes,
        });
    }

    let is_binary = sniff_binary(path, size_bytes)?;

    Ok(FileClassification {
        mode: classify_file(size_bytes, is_binary),
        size_bytes,
    })
}

/// Pure ladder classification from a known size and binary flag.
///
/// No I/O; safe to call in tests with arbitrary inputs.
pub fn classify_file(size_bytes: u64, is_binary: bool) -> FileOpenMode {
    if is_binary {
        return FileOpenMode::Binary;
    }
    if size_bytes <= THRESHOLD_NORMAL_BYTES {
        FileOpenMode::Normal
    } else if size_bytes <= THRESHOLD_LARGE_BYTES {
        FileOpenMode::LargeFile
    } else {
        FileOpenMode::LargeFileConfirm
    }
}

/// [`classify_file`] with the refusal [`classify_path`] gives a file over
/// [`THRESHOLD_MAX_BYTES`], for a size known without reading the file: a stat,
/// or the size a row recorded.
pub fn classify_size(size_bytes: u64, is_binary: bool) -> FileOpenMode {
    if size_bytes > THRESHOLD_MAX_BYTES {
        return FileOpenMode::Refused {
            reason: format!(
                "{ERR_OPEN_TOO_LARGE}: {} is over the {} limit",
                format_bytes(size_bytes),
                format_bytes(THRESHOLD_MAX_BYTES),
            ),
        };
    }
    classify_file(size_bytes, is_binary)
}

/// Returns `true` when the first [`BINARY_CHECK_BYTES`] of `path` are binary
/// ([`is_binary_bytes`]).
///
/// An empty file is never binary. Returns [`JotraError::Io`] on read failure.
fn sniff_binary(path: &Path, size_bytes: u64) -> JotraResult<bool> {
    if size_bytes == 0 {
        return Ok(false);
    }
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut reader = std::io::BufReader::new(file);
    let read_len = BINARY_CHECK_BYTES.min(size_bytes as usize);
    let mut buf = vec![0u8; read_len];
    reader.read_exact(&mut buf)?;
    Ok(is_binary_bytes(&buf))
}

/// Formats a byte count as a human-readable string ("1.2 MiB", "300 KiB", …).
fn format_bytes(n: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    if n >= GIB {
        format!("{:.1} GiB", n as f64 / GIB as f64)
    } else if n >= MIB {
        format!("{:.1} MiB", n as f64 / MIB as f64)
    } else if n >= KIB {
        format!("{:.0} KiB", n as f64 / KIB as f64)
    } else {
        format!("{} B", n)
    }
}

/// Generates a hex dump of `data` in the format:
///
/// ```text
/// 00000000  89 50 4e 47 0d 0a 1a 0a  00 00 00 0d 49 48 44 52  |.PNG........IHDR|
/// ```
///
/// Input is capped at [`HEX_DUMP_MAX_BYTES`]. When `data` was truncated (i.e.
/// the caller passed a slice from a larger source), `total_bytes` should be
/// the original file size so a truncation notice can be appended.
pub fn generate_hex_dump(data: &[u8], total_bytes: usize) -> String {
    let capped = &data[..data.len().min(HEX_DUMP_MAX_BYTES)];
    let row_count = capped.len().div_ceil(16);
    // Each row: 8 (offset) + 2 (spaces) + 3*8 + 1 (mid-gap) + 3*8 (hex) + 2 (spaces) + 1 (|) + 16 (ascii) + 2 (|\n)
    // Rough upper bound: 80 chars × rows, plus truncation notice
    let mut out = String::with_capacity(row_count * 80 + 100);

    for (row_idx, chunk) in capped.chunks(16).enumerate() {
        let offset = row_idx * 16;
        // Offset column
        out.push_str(&format!("{:08x}  ", offset));
        // Hex bytes — two groups of 8, separated by an extra space
        for (i, byte) in chunk.iter().enumerate() {
            if i == 8 {
                out.push(' ');
            }
            out.push_str(&format!("{:02x} ", byte));
        }
        // Pad to full width if chunk < 16
        let pad = 16 - chunk.len();
        for i in 0..pad {
            if chunk.len() + i == 8 {
                out.push(' ');
            }
            out.push_str("   ");
        }
        // ASCII gutter
        out.push(' ');
        out.push('|');
        for byte in chunk {
            out.push(if byte.is_ascii_graphic() || *byte == b' ' {
                *byte as char
            } else {
                '.'
            });
        }
        out.push('|');
        out.push('\n');
    }

    if total_bytes > HEX_DUMP_MAX_BYTES {
        out.push('\n');
        out.push_str(&format!(
            "[ truncated — showing first {} of {} ]",
            format_bytes(HEX_DUMP_MAX_BYTES as u64),
            format_bytes(total_bytes as u64),
        ));
        out.push('\n');
    }

    out
}

/// Filters a sequence of process arguments down to the set of file paths
/// that exist on disk and can plausibly be opened as buffers.
///
/// Designed to be fed `std::env::args_os().skip(1)` at cold launch, or
/// the `argv` slice handed to the `tauri-plugin-single-instance` callback
/// on a warm second launch. The caller is responsible for skipping arg0
/// (the binary path) — this helper does not.
///
/// The helper:
///
/// - drops arguments that begin with `-` (flags),
/// - reads a `file://` URI as the local path it names, the way a Linux
///   launcher's `%U` hands an opened file over,
/// - drops paths that do not exist or are not regular files,
/// - converts to absolute paths via [`std::fs::canonicalize`], falling back
///   to the input path when canonicalisation fails (rare but possible on
///   exotic filesystems),
/// - de-duplicates while preserving first-seen order.
///
/// Canonicalisation also strips Windows `\\?\` UNC prefixes via a final
/// `PathBuf` reconstruction so paths round-trip cleanly through the
/// frontend `openFile` IPC call.
pub fn arg_paths_from_iter<I>(iter: I) -> Vec<PathBuf>
where
    I: IntoIterator<Item = OsString>,
{
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    for raw in iter {
        let Some(candidate) = arg_path(&raw).filter(|path| path.is_file()) else {
            continue;
        };
        let resolved = resolved_path(candidate);
        if seen.insert(resolved.clone()) {
            out.push(resolved);
        }
    }

    out
}

/// The last folder among process arguments, read and resolved the way
/// [`arg_paths_from_iter`] reads the files among them, or `None` when no
/// argument names one.
///
/// One folder is open at a time (ADR-016), so a folder before the last is
/// passed over.
pub fn arg_folder_from_iter<I>(iter: I) -> Option<PathBuf>
where
    I: IntoIterator<Item = OsString>,
{
    iter.into_iter()
        .filter_map(|raw| arg_path(&raw))
        .filter(|path| path.is_dir())
        .last()
        .map(resolved_path)
}

/// The local path an argument names, or `None` for a flag and an empty one.
fn arg_path(raw: &OsStr) -> Option<PathBuf> {
    if raw.is_empty() || raw.to_str().is_some_and(|text| text.starts_with('-')) {
        return None;
    }
    Some(file_uri_path(raw).unwrap_or_else(|| PathBuf::from(raw)))
}

/// `path` as an absolute path with its links resolved, or as it came when it
/// cannot be resolved.
fn resolved_path(path: PathBuf) -> PathBuf {
    strip_unc_prefix(std::fs::canonicalize(&path).unwrap_or(path))
}

/// The local path a `file://` URI names, or `None` for any other argument and
/// for a URI that names a file on another host.
fn file_uri_path(raw: &OsStr) -> Option<PathBuf> {
    let text = raw.to_str()?;
    if !text.get(..7)?.eq_ignore_ascii_case("file://") {
        return None;
    }
    let uri = url::Url::parse(text).ok()?;
    // Windows turns a host into a network share path; the other systems refuse it.
    if uri.host_str().is_some_and(|host| !host.is_empty()) {
        return None;
    }
    uri.to_file_path().ok()
}

/// `path` without the prefix Windows canonicalisation gives it
/// ([`without_verbatim_prefix`]).
#[cfg(windows)]
pub(crate) fn strip_unc_prefix(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(without_verbatim_prefix) {
        Some(plain) => PathBuf::from(plain),
        None => path,
    }
}

/// `path` as it is: only Windows canonicalisation adds a prefix.
#[cfg(not(windows))]
pub(crate) fn strip_unc_prefix(path: PathBuf) -> PathBuf {
    path
}

/// `path` without the prefix Windows canonicalisation gives it, or `None` when
/// there is none to take off. A share is `\\?\UNC\host\share` with it and
/// `\\host\share` without.
#[cfg_attr(not(windows), allow(dead_code))]
fn without_verbatim_prefix(path: &str) -> Option<String> {
    let rest = path.strip_prefix(r"\\?\")?;
    if let Some(share) = rest.strip_prefix(r"UNC\") {
        return Some(format!(r"\\{share}"));
    }
    let is_drive = rest.as_bytes().get(1) == Some(&b':');
    is_drive.then(|| rest.to_string())
}

/// Returns the file name component of `path` as an owned string, or
/// `"untitled"` when the path has no usable file name.
pub fn extract_filename(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("untitled")
        .to_string()
}

/// `true` when the first [`BINARY_CHECK_BYTES`] of `data` hold a NUL: a NUL
/// byte when they declare no text encoding, a NUL character in the text after
/// the byte order mark when they declare one
/// ([`crate::text_encoding::sniffs_binary`]).
///
/// UTF-16 has a NUL in nearly every unit of Latin text, so a byte order mark
/// or the shape of UTF-16 ([`crate::text_encoding::declared`]) is asked about
/// before the NUL is (ADR-049).
///
/// The in-memory half of the heuristic [`sniff_binary`] applies from a path:
/// a caller that already holds the bytes (a read-only row's content, read
/// once for its own purposes) sniffs from them directly rather than reading
/// the file a second time. An empty slice is never binary.
pub fn is_binary_bytes(data: &[u8]) -> bool {
    let checked = &data[..data.len().min(BINARY_CHECK_BYTES)];
    !checked.is_empty() && crate::text_encoding::sniffs_binary(checked)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The prefix is taken off on Windows alone, so that the preview takes it
    /// off in the same one place is read from the source.
    #[test]
    fn the_preview_reads_a_verbatim_path_the_way_a_launch_does() {
        let preview = include_str!("preview/protocol.rs");
        assert!(!preview.contains("fn strip_unc_prefix("));
        assert!(preview.contains("use crate::file_ops::strip_unc_prefix;"));
    }

    #[test]
    fn a_verbatim_path_reads_as_the_path_that_opens_the_same_place() {
        for (verbatim, plain) in [
            (r"\\?\C:\Users\me\project", Some(r"C:\Users\me\project")),
            (
                r"\\?\UNC\wsl.localhost\Ubuntu\home\me\project",
                Some(r"\\wsl.localhost\Ubuntu\home\me\project"),
            ),
            (r"\\?\Volume{4c1b02c1}\project", None),
            (r"C:\Users\me\project", None),
            (r"\\server\share\project", None),
            ("/home/me/project", None),
        ] {
            assert_eq!(
                without_verbatim_prefix(verbatim).as_deref(),
                plain,
                "{verbatim}"
            );
        }
    }
}
