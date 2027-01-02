use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use jotra_core::notes::containment::{self, lookup};
use jotra_storage::atomic::CarriedMetadata;
use jotra_storage::note_ops::TrashedFile;
use jotra_storage::paths::strip_verbatim_prefix;

use crate::poison::recover_poison;

/// How long taking a blessing away waits for a file to say where its path
/// leads. A closing tab waits for it.
const RESOLVED_BLESSING_LIMIT: Duration = Duration::from_millis(250);

/// How many trashed files an Undo is held for: as many as there are toasts on
/// screen at once to ask for one.
const TRASH_UNDOS_HELD: usize = 4;

#[derive(Default, Debug)]
struct Inner {
    pending_open: HashSet<String>,
    blessed_sources: HashSet<String>,
    rename_undo: Option<(String, RenameUndo)>,
    /// Oldest first, at most [`TRASH_UNDOS_HELD`].
    trash_undos: VecDeque<(String, TrashUndo)>,
}

/// What `Undo rename` may touch: the note's file as the rename left it, the
/// name it had before, and the files the rename rewrote.
///
/// Held here and handed to the webview only as a token, so an undo writes the
/// files Rust itself rewrote and no path the webview names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameUndo {
    /// Where the renamed note is now.
    pub renamed: PathBuf,
    /// The file name it had before the rename.
    pub previous_name: String,
    /// The files the rename rewrote, in the order it wrote them.
    pub updated: Vec<String>,
}

/// What the Undo after Move to Trash puts back: the file the system put in its
/// trash, and what Jotra kept of it for when the trash will not give it back.
///
/// Held here and handed to the webview only as a token, like [`RenameUndo`],
/// so the undo writes the file Rust trashed and no path the webview names.
#[derive(Clone, PartialEq, Eq)]
pub struct TrashUndo {
    /// Where the file was, and what finds it in the trash.
    pub trashed: TrashedFile,
    /// What the file held, or `None` when it was not kept: only the file in
    /// the trash brings it back then.
    pub bytes: Option<Vec<u8>>,
    /// What the file carried beside its bytes.
    pub metadata: CarriedMetadata,
}

impl std::fmt::Debug for TrashUndo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrashUndo")
            .field("bytes", &self.bytes.as_ref().map(Vec::len))
            .finish_non_exhaustive()
    }
}

/// A token nobody can guess, or `None` when the system has no randomness.
fn mint_token() -> Option<String> {
    let mut bytes = [0u8; 16];
    match getrandom::fill(&mut bytes) {
        Ok(()) => Some(bytes.iter().map(|b| format!("{b:02x}")).collect()),
        Err(error) => {
            tracing::warn!(%error, "no undo token could be minted");
            None
        }
    }
}

#[derive(Default, Debug)]
pub struct AuthorizedPaths {
    inner: Mutex<Inner>,
}

impl AuthorizedPaths {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_for_open(&self, canonical: String) {
        let mut guard = recover_poison(
            self.inner.lock(),
            "security::authorized_paths::record_for_open",
        );
        guard.pending_open.insert(canonical);
    }

    pub fn consume_for_open(&self, canonical: &str) -> bool {
        let mut guard = recover_poison(
            self.inner.lock(),
            "security::authorized_paths::consume_for_open",
        );
        guard.pending_open.remove(canonical)
    }

    /// Hands a waiting open authorization back without opening anything.
    ///
    /// The one-shot token a not-downloaded answer recorded is spent by the
    /// open that follows the bytes landing. A download that ends any other way
    /// never performs that open, so the token goes back here rather than
    /// sitting in the set for the rest of the session.
    pub fn discard_pending_open(&self, canonical: &str) -> bool {
        let mut guard = recover_poison(
            self.inner.lock(),
            "security::authorized_paths::discard_pending_open",
        );
        guard.pending_open.remove(canonical)
    }

    /// Whether `canonical` has an open authorization waiting, without
    /// spending it. Used by the download gate: the token belongs to the open
    /// that follows the download, not to the download.
    pub fn is_pending_open(&self, canonical: &str) -> bool {
        let guard = recover_poison(
            self.inner.lock(),
            "security::authorized_paths::is_pending_open",
        );
        guard.pending_open.contains(canonical)
    }

    pub fn record_blessed_source(&self, canonical: String) {
        let mut guard = recover_poison(
            self.inner.lock(),
            "security::authorized_paths::record_blessed_source",
        );
        guard.blessed_sources.insert(canonical);
    }

    pub fn is_blessed_source(&self, canonical: &str) -> bool {
        let guard = recover_poison(
            self.inner.lock(),
            "security::authorized_paths::is_blessed_source",
        );
        guard.blessed_sources.contains(canonical)
    }

    /// Blesses a stored source path and, when it resolves, its canonical form.
    ///
    /// The stored path is what a save presents; resolving can fail outright for
    /// a file deleted while its tab was away, and refusing there would leave
    /// that tab unable to recreate the file it came from.
    pub fn bless_source_path(&self, stored: &str) {
        if let Ok(canonical) = canonicalize_for_authorization(Path::new(stored)) {
            self.record_blessed_source(canonical);
        }
        self.record_blessed_source(stored.to_string());
    }

    /// [`Self::revoke_blessed_sources`] of one path.
    pub fn revoke_blessed_source(&self, stored: &str) {
        self.revoke_blessed_sources(&[stored.to_string()]);
    }

    /// Takes the blessing of every path in `stored` away, in both forms it may
    /// have been recorded under: the stored path, and the one it leads to.
    ///
    /// The stored form, which is the one a save presents, goes at once. The
    /// other goes for a file that says where its path leads before
    /// [`RESOLVED_BLESSING_LIMIT`]: a share that stopped answering keeps no
    /// closing tab waiting. Answers every path a blessing was taken from, for
    /// the caller to give back what an open tab shows.
    pub fn revoke_blessed_sources(&self, stored: &[String]) -> Vec<String> {
        self.forget_blessed(stored.iter());
        let led_to = lookup::ask_each(
            stored.to_vec(),
            Instant::now() + RESOLVED_BLESSING_LIMIT,
            |path: String| canonicalize_for_authorization(Path::new(&path)).ok(),
        );
        self.forget_blessed(led_to.iter().flatten().flatten());
        let mut taken = stored.to_vec();
        taken.extend(led_to.into_iter().flatten().flatten());
        taken
    }

    fn forget_blessed<'a>(&self, paths: impl Iterator<Item = &'a String>) {
        let mut guard = recover_poison(
            self.inner.lock(),
            "security::authorized_paths::forget_blessed",
        );
        for path in paths {
            guard.blessed_sources.remove(path);
        }
    }

    /// Holds the one rename `Undo rename` can put back, replacing any earlier
    /// one, and answers the token the webview presents to undo it. `None` when
    /// the system has no randomness to mint one with, which leaves the rename
    /// without an undo rather than with a guessable one.
    pub fn hold_rename_undo(&self, undo: RenameUndo) -> Option<String> {
        let mut bytes = [0u8; 16];
        let token = match getrandom::fill(&mut bytes) {
            Ok(()) => bytes.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            Err(error) => {
                tracing::warn!(%error, "no undo token could be minted for a rename");
                self.clear_rename_undo();
                return None;
            }
        };
        let mut guard = recover_poison(
            self.inner.lock(),
            "security::authorized_paths::hold_rename_undo",
        );
        guard.rename_undo = Some((token.clone(), undo));
        Some(token)
    }

    /// Spends `token`: the rename it stands for, once. A token that is not the
    /// one held answers `None` and leaves the held rename where it is.
    pub fn take_rename_undo(&self, token: &str) -> Option<RenameUndo> {
        let mut guard = recover_poison(
            self.inner.lock(),
            "security::authorized_paths::take_rename_undo",
        );
        match guard.rename_undo.as_ref() {
            Some((held, _)) if held == token => guard.rename_undo.take().map(|(_, undo)| undo),
            _ => None,
        }
    }

    /// Drops the held rename, so no token undoes it.
    pub fn clear_rename_undo(&self) {
        let mut guard = recover_poison(
            self.inner.lock(),
            "security::authorized_paths::clear_rename_undo",
        );
        guard.rename_undo = None;
    }

    /// Holds a trashed file for its Undo and answers the token the webview
    /// presents to undo it, letting go of the oldest one past
    /// [`TRASH_UNDOS_HELD`]. `None` when the system has no randomness to mint
    /// one with.
    pub fn hold_trash_undo(&self, undo: TrashUndo) -> Option<String> {
        let token = mint_token()?;
        let mut guard = recover_poison(
            self.inner.lock(),
            "security::authorized_paths::hold_trash_undo",
        );
        guard.trash_undos.push_back((token.clone(), undo));
        if guard.trash_undos.len() > TRASH_UNDOS_HELD {
            guard.trash_undos.pop_front();
        }
        Some(token)
    }

    /// Spends `token`: the trashed file it stands for, once. The others stay
    /// held.
    pub fn take_trash_undo(&self, token: &str) -> Option<TrashUndo> {
        let mut guard = recover_poison(
            self.inner.lock(),
            "security::authorized_paths::take_trash_undo",
        );
        let at = guard
            .trash_undos
            .iter()
            .position(|(held, _)| held == token)?;
        guard.trash_undos.remove(at).map(|(_, undo)| undo)
    }

    pub fn pending_open_len(&self) -> usize {
        let guard = recover_poison(
            self.inner.lock(),
            "security::authorized_paths::pending_open_len",
        );
        guard.pending_open.len()
    }
}

/// `true` on the platforms whose default filesystem is case-preserving but
/// case-insensitive.
#[cfg(any(target_os = "macos", target_os = "windows"))]
const CASE_INSENSITIVE_FILESYSTEM: bool = true;
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const CASE_INSENSITIVE_FILESYSTEM: bool = false;

/// Compares two already-canonical path strings for authorization.
///
/// Case-insensitive on macOS and Windows, where APFS and NTFS are
/// case-preserving but case-insensitive by default, and byte-exact on Linux.
/// Without this a case-only rename of a file that is open — `notes.md` to
/// `Notes.md`, which APFS performs in place — makes the canonical round trip
/// disagree with the stored path and turns every later save into an
/// unauthorized write.
///
/// Unicode normalisation needs no handling here. Both sides come out of
/// [`canonicalize_for_authorization`], which returns the filesystem's own
/// normalisation of the name, so an NFC and an NFD spelling of the same file
/// arrive already agreeing.
pub fn paths_equal_for_authorization(a: &str, b: &str) -> bool {
    if CASE_INSENSITIVE_FILESYSTEM {
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

pub fn canonicalize_for_authorization(path: &Path) -> std::io::Result<String> {
    let canonical: PathBuf = lookup::canonicalize(path)?;
    let stripped = strip_verbatim_prefix(canonical);
    stripped
        .into_os_string()
        .into_string()
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "non-utf8 path"))
}

/// Canonicalize a containment root (workspace or inbox folder) to the same
/// form `canonicalize_for_authorization` produces for candidate paths.
///
/// Both sides of the `starts_with` containment check must agree: on Windows,
/// `std::fs::canonicalize` prefixes `\\?\`, and a root stored with the prefix
/// never matches a candidate stripped of it. The stores strip it the same way
/// ([`strip_verbatim_prefix`]), so an authorized path and an indexed one are
/// one spelling.
pub fn canonicalize_root(path: &Path) -> std::io::Result<PathBuf> {
    Ok(strip_verbatim_prefix(lookup::canonicalize(path)?))
}

/// [`jotra_core::notes::containment::resolve_for_containment`] in the spelling
/// every other path in this crate carries.
///
/// The walk-up rule lives in `jotra-core` because the MCP tool surface applies
/// it to a path a client chose (ADR-031 rule 3.7) and that crate imports no
/// tauri. What is added here is the Windows verbatim prefix and the `String`
/// the authorized-path stores are keyed by, so an authorized path and an
/// indexed one stay one spelling.
pub fn resolve_for_containment(path: &Path) -> Option<String> {
    let resolved = containment::resolve_for_containment(path)?;
    strip_verbatim_prefix(resolved)
        .into_os_string()
        .into_string()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_file(dir: &TempDir, name: &str) -> String {
        let p = dir.path().join(name);
        std::fs::write(&p, "x").unwrap();
        canonicalize_for_authorization(&p).unwrap()
    }

    #[test]
    fn record_then_consume_is_single_use() {
        let dir = TempDir::new().unwrap();
        let canonical = make_file(&dir, "single.txt");
        let auth = AuthorizedPaths::new();

        auth.record_for_open(canonical.clone());
        assert!(auth.consume_for_open(&canonical));
        assert!(!auth.consume_for_open(&canonical));
    }

    #[test]
    fn pending_open_reads_the_token_without_spending_it() {
        let dir = TempDir::new().unwrap();
        let canonical = make_file(&dir, "pending.txt");
        let auth = AuthorizedPaths::new();

        assert!(!auth.is_pending_open(&canonical));
        auth.record_for_open(canonical.clone());
        assert!(auth.is_pending_open(&canonical));
        assert!(auth.is_pending_open(&canonical));
        assert!(auth.consume_for_open(&canonical));
        assert!(!auth.is_pending_open(&canonical));
    }

    #[test]
    fn discarding_a_token_takes_only_that_path_out_of_the_set() {
        let dir = TempDir::new().unwrap();
        let canonical = make_file(&dir, "given-back.txt");
        let other = make_file(&dir, "kept.txt");
        let auth = AuthorizedPaths::new();
        auth.record_for_open(canonical.clone());
        auth.record_for_open(other.clone());

        assert!(auth.discard_pending_open(&canonical));
        assert!(!auth.is_pending_open(&canonical));
        assert!(auth.is_pending_open(&other));
        assert_eq!(auth.pending_open_len(), 1);

        // A path with no token to give back says so rather than failing.
        assert!(!auth.discard_pending_open(&canonical));
    }

    #[test]
    fn consume_unrecorded_path_is_false() {
        let auth = AuthorizedPaths::new();
        assert!(!auth.consume_for_open("/tmp/never-recorded-xyz"));
    }

    #[test]
    fn record_is_idempotent_but_still_single_use() {
        let dir = TempDir::new().unwrap();
        let canonical = make_file(&dir, "idempotent.txt");
        let auth = AuthorizedPaths::new();

        auth.record_for_open(canonical.clone());
        auth.record_for_open(canonical.clone());
        assert_eq!(auth.pending_open_len(), 1);
        assert!(auth.consume_for_open(&canonical));
        assert!(!auth.consume_for_open(&canonical));
    }

    #[test]
    fn revoking_a_source_takes_both_recorded_forms() {
        let dir = TempDir::new().expect("tempdir");
        let canonical = make_file(&dir, "revoke.txt");
        let stored = dir.path().join("revoke.txt").to_string_lossy().into_owned();
        let auth = AuthorizedPaths::new();
        auth.record_blessed_source(stored.clone());
        auth.record_blessed_source(canonical.clone());

        auth.revoke_blessed_source(&stored);

        assert!(!auth.is_blessed_source(&stored));
        assert!(!auth.is_blessed_source(&canonical));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn a_source_that_does_not_answer_is_taken_away_with_the_others() {
        let dir = TempDir::new().expect("tempdir");
        let (silent, leads_to) = (make_file(&dir, "silent.txt"), make_file(&dir, "other.txt"));
        let stored = dir.path().join("other.txt").to_string_lossy().into_owned();
        let auth = AuthorizedPaths::new();
        for path in [&silent, &stored, &leads_to] {
            auth.record_blessed_source(path.clone());
        }
        let stopped = lookup::stop_answering(Path::new(&silent));

        auth.revoke_blessed_sources(&[silent.clone(), stored.clone()]);

        assert_eq!(stopped.waiting(), 1, "the file was asked about");
        for path in [&silent, &stored, &leads_to] {
            assert!(!auth.is_blessed_source(path), "{path}");
        }
    }

    fn undo(name: &str) -> RenameUndo {
        RenameUndo {
            renamed: PathBuf::from(format!("/notes/{name}.md")),
            previous_name: "Old.md".to_string(),
            updated: vec!["/notes/First.md".to_string()],
        }
    }

    #[test]
    fn a_rename_undo_is_spent_once_and_only_with_its_token() {
        let auth = AuthorizedPaths::new();
        let token = auth.hold_rename_undo(undo("New")).expect("a token");

        assert_eq!(auth.take_rename_undo("not-the-token"), None);
        assert_eq!(auth.take_rename_undo(&token), Some(undo("New")));
        assert_eq!(auth.take_rename_undo(&token), None);
    }

    #[test]
    fn a_later_rename_replaces_the_undo_held_for_an_earlier_one() {
        let auth = AuthorizedPaths::new();
        let first = auth.hold_rename_undo(undo("First")).expect("a token");
        let second = auth.hold_rename_undo(undo("Second")).expect("a token");

        assert_ne!(first, second);
        assert_eq!(auth.take_rename_undo(&first), None);
        assert_eq!(auth.take_rename_undo(&second), Some(undo("Second")));
    }

    fn trashed(name: &str) -> TrashUndo {
        TrashUndo {
            trashed: TrashedFile {
                path: PathBuf::from(format!("/notes/{name}.md")),
                place: None,
                identity: None,
            },
            bytes: Some(b"what it held".to_vec()),
            metadata: CarriedMetadata::default(),
        }
    }

    #[test]
    fn a_trash_undo_is_spent_once_and_only_with_its_token() {
        let auth = AuthorizedPaths::new();
        let first = auth.hold_trash_undo(trashed("First")).expect("a token");
        let second = auth.hold_trash_undo(trashed("Second")).expect("a token");

        assert_ne!(first, second);
        assert_eq!(auth.take_trash_undo("not-the-token"), None);
        assert_eq!(auth.take_trash_undo(&first), Some(trashed("First")));
        assert_eq!(auth.take_trash_undo(&first), None);
        assert_eq!(auth.take_trash_undo(&second), Some(trashed("Second")));
    }

    #[test]
    fn the_oldest_trash_undo_is_let_go_past_the_last_four() {
        let auth = AuthorizedPaths::new();
        let tokens: Vec<String> = (1..=TRASH_UNDOS_HELD + 1)
            .map(|n| {
                auth.hold_trash_undo(trashed(&n.to_string()))
                    .expect("a token")
            })
            .collect();

        assert_eq!(auth.take_trash_undo(&tokens[0]), None);
        for (n, token) in (2..).zip(&tokens[1..]) {
            assert_eq!(
                auth.take_trash_undo(token),
                Some(trashed(&n.to_string())),
                "the undo of file {n}"
            );
        }
    }

    #[test]
    fn a_held_trash_undo_prints_no_text_of_the_file() {
        let printed = format!("{:?}", trashed("Secret"));

        assert!(!printed.contains("Secret"), "{printed}");
        assert!(printed.contains("12"), "{printed}");
    }

    #[test]
    fn blessed_source_is_session_lived_not_consumed() {
        let dir = TempDir::new().unwrap();
        let canonical = make_file(&dir, "bless.txt");
        let auth = AuthorizedPaths::new();

        auth.record_blessed_source(canonical.clone());
        assert!(auth.is_blessed_source(&canonical));
        assert!(auth.is_blessed_source(&canonical));
        assert!(!auth.is_blessed_source("/other/unblessed"));
    }

    #[test]
    fn canonicalize_resolves_relative_to_absolute() {
        let dir = TempDir::new().unwrap();
        let p = dir.path().join("rel.txt");
        std::fs::write(&p, "y").unwrap();

        let canonical = canonicalize_for_authorization(&p).unwrap();
        assert!(std::path::Path::new(&canonical).is_absolute());
    }

    #[test]
    fn root_and_candidate_canonical_forms_agree_for_containment() {
        // A root canonicalized via canonicalize_root must be a starts_with
        // prefix of any contained candidate canonicalized via
        // canonicalize_for_authorization (on Windows both sides strip \\?\).
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("inbox");
        std::fs::create_dir(&sub).unwrap();
        let file = sub.join("note.md");
        std::fs::write(&file, "x").unwrap();

        let root = canonicalize_root(&sub).unwrap();
        let candidate = canonicalize_for_authorization(&file).unwrap();
        assert!(
            std::path::Path::new(&candidate).starts_with(&root),
            "candidate {candidate} must sit under root {}",
            root.display()
        );
    }

    #[test]
    fn paths_equal_for_authorization_matches_an_identical_path() {
        assert!(paths_equal_for_authorization(
            "/home/u/Jotra/note.md",
            "/home/u/Jotra/note.md"
        ));
        assert!(!paths_equal_for_authorization(
            "/home/u/Jotra/note.md",
            "/home/u/Jotra/other.md"
        ));
    }

    #[test]
    fn paths_equal_for_authorization_follows_the_platform_on_case() {
        let differs_only_by_case =
            paths_equal_for_authorization("/home/u/Jotra/Note.md", "/home/u/Jotra/note.md");
        assert_eq!(differs_only_by_case, CASE_INSENSITIVE_FILESYSTEM);
    }

    #[test]
    fn canonicalize_fails_on_missing_file() {
        let result = canonicalize_for_authorization(std::path::Path::new(
            "/this/path/should/not/exist/xyz123",
        ));
        assert!(result.is_err());
    }

    #[test]
    fn canonicalize_resolves_symlinks_to_target() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("real.txt");
        std::fs::write(&target, "z").unwrap();
        let link = dir.path().join("link.txt");

        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&target, &link).unwrap();

        let via_link = canonicalize_for_authorization(&link).unwrap();
        let via_target = canonicalize_for_authorization(&target).unwrap();
        assert_eq!(via_link, via_target);
    }

    #[test]
    fn record_and_consume_treat_canonical_paths_as_keys() {
        let dir = TempDir::new().unwrap();
        let canonical = make_file(&dir, "key.txt");
        let auth = AuthorizedPaths::new();

        auth.record_for_open(canonical.clone());

        let upper = canonical.to_uppercase();
        if upper != canonical {
            assert!(!auth.consume_for_open(&upper));
        }
        assert!(auth.consume_for_open(&canonical));
    }
}
