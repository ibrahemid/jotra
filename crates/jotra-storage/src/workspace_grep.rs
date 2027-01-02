//! On-demand content search over the open workspace folder (ADR-026).
//!
//! One thread walks the folder (the shared
//! [`crate::workspace_search::build_walk`], so the ignore policy matches name
//! search) in the order of its paths and numbers every file. A few readers take
//! the files as they come, decode each the way the editor opens it and look for
//! a literal match of the user's query. They finish in any order, so a single
//! collector thread puts the files back in the order of the walk, batches their
//! hits and drives the caller's `on_batch` sink: a file's hits arrive together,
//! and the same folder gives the same list every time. Keeping the sink on one
//! thread lets the batch boundary be a real timer instead of a per-thread guess.
//!
//! Two independent stop conditions:
//! - **cancellation** — the `cancelled` closure (generation comparison, in the
//!   Tauri layer) is checked between files and between matches; when a newer
//!   query supersedes this one the walk quits and the outcome reports
//!   `cancelled`.
//! - **the result cap** — a separate `cap_reached` flag flips once the hits
//!   found fill `max_results` whatever the files still being read hold, and
//!   quits the walk. The outcome reports `truncated`, not `cancelled`.
//!
//! Progress is observable while the walk runs: callers may pass a
//! [`ScanObserver`], called with the running scanned-file count as each file is
//! reached, which is the only signal that is synchronous with the reading itself
//! (the batch sink runs on the collector thread).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use jotra_core::file_ops::{is_binary_bytes, BINARY_CHECK_BYTES};
use jotra_core::search::{content_snippet, editor_lines, SnippetSegment};
use jotra_core::text_encoding::decode_file;
use serde::Serialize;

use crate::errors::{StorageError, StorageResult};
use crate::workspace_search::walk_entering;

/// A parameterized content search request.
pub struct GrepRequest {
    /// Canonical workspace root to search under.
    pub root: PathBuf,
    /// Canonical folder under `root` that is not searched, so its matches use
    /// up nothing of the result cap.
    pub left_out: Option<PathBuf>,
    /// Raw user query, matched as a case-insensitive literal.
    pub query: String,
    /// Monotonic generation this search belongs to (for cancellation).
    pub generation: u64,
}

/// Bounds on a single content search.
#[derive(Debug, Clone, Copy)]
pub struct GrepLimits {
    /// Files larger than this are skipped.
    pub max_file_bytes: u64,
    /// Total hits after which the search stops and reports `truncated`.
    pub max_results: usize,
    /// Longest matched-line snippet in bytes; longer lines are elided, not
    /// dropped.
    pub max_line_bytes: usize,
}

impl Default for GrepLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 2 * 1024 * 1024,
            max_results: 500,
            max_line_bytes: 512,
        }
    }
}

/// Observes walk progress: called with the running count of scanned files
/// just before each file is greped. Invoked from every reader, so it must be
/// cheap and must not block; a caller that flips its cancellation state here is
/// seen by the walk on its next check.
pub type ScanObserver = Arc<dyn Fn(usize) + Send + Sync>;

/// One content-search match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContentHit {
    /// Workspace-relative path of the file (forward-slash separated).
    pub path: String,
    /// 1-based line number of the match, as the editor numbers lines
    /// ([`editor_lines`]).
    pub line: u64,
    /// Highlighted, length-capped snippet of the matched line.
    pub snippet: Vec<SnippetSegment>,
}

/// Terminal report for a content search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct GrepOutcome {
    /// Number of hits delivered (never exceeds `max_results`).
    pub hit_count: usize,
    /// Number of files actually searched.
    pub files_scanned: usize,
    /// `true` when the result cap was hit and matches remain.
    pub truncated: bool,
    /// `true` when a newer query cancelled this one before it finished.
    pub cancelled: bool,
    /// Files left unsearched because their bytes are not on this machine: a
    /// read would make the sync provider download each one (RC-22).
    pub skipped_not_downloaded: usize,
}

/// Whether a walked file's bytes are somewhere else, from the metadata the
/// walk already read.
type DatalessCheck = Arc<dyn Fn(&Path, &std::fs::Metadata) -> bool + Send + Sync>;

/// macOS: `SF_DATALESS` in the stat flags, which an evicted iCloud file
/// carries. An evicted file reports its full logical size, so the size cap
/// does not skip it.
#[cfg(target_os = "macos")]
fn metadata_is_dataless(_path: &Path, metadata: &std::fs::Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    jotra_core::notes::guard::is_not_downloaded(Some(metadata.st_flags()))
}

/// Every other platform reports no such state.
#[cfg(not(target_os = "macos"))]
fn metadata_is_dataless(_path: &Path, _metadata: &std::fs::Metadata) -> bool {
    false
}

/// Flush a batch after this many hits accumulate.
const FLUSH_LEN: usize = 32;
/// Flush a partial batch after this long without reaching [`FLUSH_LEN`].
const FLUSH_INTERVAL: Duration = Duration::from_millis(100);

/// How many files the walk gets ahead of the readers before it waits for them.
const FILES_AHEAD: usize = 256;
/// The most readers a search starts.
const MAX_READERS: usize = 12;

/// Escapes regex metacharacters so the query matches as a literal.
fn escape_literal(query: &str) -> String {
    const META: &str = r"\.^$|()[]{}*+?";
    let mut out = String::with_capacity(query.len() * 2);
    for c in query.chars() {
        if META.contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Searches `req.root` for `req.query`, streaming batches of hits to `on_batch`
/// and returning the terminal [`GrepOutcome`]. See the module docs for the
/// collector shape and stop conditions.
pub fn search_workspace_content(
    req: GrepRequest,
    limits: GrepLimits,
    cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
    on_batch: Box<dyn FnMut(Vec<ContentHit>) + Send>,
    on_scanned: Option<ScanObserver>,
) -> StorageResult<GrepOutcome> {
    run_search(
        req,
        limits,
        cancelled,
        on_batch,
        on_scanned,
        FLUSH_LEN,
        FLUSH_INTERVAL,
        Arc::new(metadata_is_dataless),
    )
}

#[allow(clippy::too_many_arguments)]
fn run_search(
    req: GrepRequest,
    limits: GrepLimits,
    cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
    on_batch: Box<dyn FnMut(Vec<ContentHit>) + Send>,
    on_scanned: Option<ScanObserver>,
    flush_len: usize,
    flush_interval: Duration,
    dataless: DatalessCheck,
) -> StorageResult<GrepOutcome> {
    if req.query.trim().is_empty() {
        return Ok(GrepOutcome {
            hit_count: 0,
            files_scanned: 0,
            truncated: false,
            cancelled: cancelled(),
            skipped_not_downloaded: 0,
        });
    }

    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(true)
        .line_terminator(Some(b'\n'))
        .build(&escape_literal(&req.query))
        .map_err(|e| StorageError::Search(e.to_string()))?;

    let cap_reached = Arc::new(AtomicBool::new(false));
    let files_scanned = AtomicUsize::new(0);
    let skipped_not_downloaded = AtomicUsize::new(0);
    let readers = std::thread::available_parallelism()
        .map_or(1, |threads| threads.get())
        .min(MAX_READERS);

    let (hit_count, truncated) = std::thread::scope(|scope| {
        let (files, to_read) = mpsc::sync_channel::<Candidate>(FILES_AHEAD);
        let (found, results) = mpsc::channel::<FileHits>();

        let collector = {
            let cap_reached = Arc::clone(&cap_reached);
            let cancelled = Arc::clone(&cancelled);
            let mut on_batch = on_batch;
            scope.spawn(move || {
                run_collector(
                    results,
                    limits.max_results,
                    flush_len,
                    flush_interval,
                    cap_reached,
                    cancelled,
                    on_batch.as_mut(),
                )
            })
        };

        // The readers hold the only handles to what they take from and send to,
        // so the walk and the collector end when the last of them does.
        let to_read = Arc::new(Mutex::new(to_read));
        for _ in 0..readers {
            let to_read = Arc::clone(&to_read);
            let found = found.clone();
            let reader = Reader {
                matcher: matcher.clone(),
                query: &req.query,
                limits,
                dataless: &dataless,
                on_scanned: on_scanned.as_ref(),
                files_scanned: &files_scanned,
                skipped_not_downloaded: &skipped_not_downloaded,
                cancelled: cancelled.as_ref(),
            };
            scope.spawn(move || {
                while !(reader.cancelled)() {
                    let next = to_read
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .recv();
                    let Ok(file) = next else { break };
                    let hits = reader.hits_in(&file);
                    let index = file.index;
                    if found.send(FileHits { index, hits }).is_err() {
                        break;
                    }
                }
            });
        }
        drop((to_read, found));

        hand_out_files(&req.root, req.left_out.clone(), &files, &|| {
            cancelled() || cap_reached.load(Ordering::Relaxed)
        });
        drop(files);
        collector.join().unwrap_or((0, false))
    });

    Ok(GrepOutcome {
        hit_count,
        files_scanned: files_scanned.into_inner(),
        truncated,
        cancelled: cancelled(),
        skipped_not_downloaded: skipped_not_downloaded.into_inner(),
    })
}

/// A file to search, numbered in the order of the walk.
struct Candidate {
    index: usize,
    path: PathBuf,
    /// The path a hit carries ([`relative_display`]).
    shown: String,
}

/// The hits of one file in line order, under the number of its [`Candidate`].
struct FileHits {
    index: usize,
    hits: Vec<ContentHit>,
}

/// Walks `root` in the order of its paths, one folder's names after another, and
/// hands every file to the readers until it is told to stop or none is left. It
/// does not enter `left_out`.
fn hand_out_files(
    root: &Path,
    left_out: Option<PathBuf>,
    files: &mpsc::SyncSender<Candidate>,
    stopped: &dyn Fn() -> bool,
) {
    let mut walk = walk_entering(root, move |path| left_out.as_deref() != Some(path));
    walk.sort_by_file_name(|a, b| a.cmp(b));
    let mut index = 0;
    for entry in walk.build().flatten() {
        if stopped() {
            return;
        }
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let Some(shown) = relative_display(root, entry.path()) else {
            continue;
        };
        let path = entry.into_path();
        if files.send(Candidate { index, path, shown }).is_err() {
            return;
        }
        index += 1;
    }
}

/// One thread's share of a search.
struct Reader<'a> {
    /// A matcher of its own: a shared one makes the threads wait for each other.
    matcher: RegexMatcher,
    query: &'a str,
    limits: GrepLimits,
    dataless: &'a DatalessCheck,
    on_scanned: Option<&'a ScanObserver>,
    files_scanned: &'a AtomicUsize,
    skipped_not_downloaded: &'a AtomicUsize,
    cancelled: &'a (dyn Fn() -> bool + Send + Sync),
}

impl Reader<'_> {
    /// One hit for every line of `file` that matches, none for a file that is
    /// not searched: one not on this machine, over the size limit, or not text.
    fn hits_in(&self, file: &Candidate) -> Vec<ContentHit> {
        let mut size = 0;
        if let Ok(metadata) = std::fs::symlink_metadata(&file.path) {
            if (self.dataless)(&file.path, &metadata) {
                self.skipped_not_downloaded.fetch_add(1, Ordering::Relaxed);
                return Vec::new();
            }
            size = metadata.len();
            if size > self.limits.max_file_bytes {
                return Vec::new();
            }
        }
        let scanned = self.files_scanned.fetch_add(1, Ordering::Relaxed) + 1;
        if let Some(observe) = self.on_scanned {
            observe(scanned);
        }

        let Ok(opened) = std::fs::File::open(&file.path) else {
            return Vec::new();
        };
        let Some(bytes) = read_within(opened, size, self.limits.max_file_bytes) else {
            return Vec::new();
        };
        // A plain word has the same bytes in every encoding but UTF-16, which
        // puts a zero beside each letter, so a file without them holds no match
        // and is not decoded.
        if self.query.is_ascii() && !bytes.contains(&0) && !self.matches(&bytes) {
            return Vec::new();
        }
        let Some(decoded) = decode_file(&bytes) else {
            return Vec::new();
        };
        if !self.matches(decoded.text.as_bytes()) {
            return Vec::new();
        }

        let mut hits = Vec::new();
        for (line, number) in editor_lines(&decoded.text).zip(1u64..) {
            if !self.matches(line.as_bytes()) {
                continue;
            }
            hits.push(ContentHit {
                path: file.shown.clone(),
                line: number,
                snippet: content_snippet(line, self.query, self.limits.max_line_bytes),
            });
            if hits.len() >= self.limits.max_results || (self.cancelled)() {
                break;
            }
        }
        hits
    }

    fn matches(&self, text: &[u8]) -> bool {
        self.matcher.is_match(text).unwrap_or(false)
    }
}

/// The bytes of `file`, or `None` when it cannot be read, is not text or holds
/// more than `limit`. `size` is how many it held a moment ago.
///
/// Whether it is text is told from its first bytes, as [`decode_file`] tells it,
/// so the rest of a photo is never read.
fn read_within(mut file: impl Read, size: u64, limit: u64) -> Option<Vec<u8>> {
    let most = limit.saturating_add(1);
    let checked = most.min(BINARY_CHECK_BYTES as u64);
    let mut bytes = Vec::with_capacity(BINARY_CHECK_BYTES);
    file.by_ref().take(checked).read_to_end(&mut bytes).ok()?;
    if is_binary_bytes(&bytes) {
        return None;
    }
    if bytes.len() as u64 == checked {
        let rest = size.min(limit).saturating_sub(checked);
        bytes.reserve(usize::try_from(rest).ok()?.saturating_add(1));
        file.take(most - checked).read_to_end(&mut bytes).ok()?;
    }
    (bytes.len() as u64 <= limit).then_some(bytes)
}

/// Workspace-relative, forward-slash display path for a hit.
fn relative_display(root: &std::path::Path, path: &std::path::Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    if rel.as_os_str().is_empty() {
        return None;
    }
    let mut s = rel.to_string_lossy().into_owned();
    if std::path::MAIN_SEPARATOR == '\\' {
        s = s.replace('\\', "/");
    }
    Some(s)
}

/// Drains `rx`, putting the files back in the order of their numbers, batching
/// their hits and invoking `on_batch`. Flushes once `flush_len` hits are in the
/// batch or after `flush_interval`, whichever comes first, using a moving
/// deadline so a steady stream still flushes on time. A batch ends with the last
/// hit of a file.
///
/// Stops once `max_results` hits are delivered and returns
/// `(hit_count, truncated)`. `cap_reached` is set as soon as the hits at hand
/// are enough for that, which can be while an earlier file is still being read:
/// no file after them can add one, and none of theirs is kept.
fn run_collector(
    rx: mpsc::Receiver<FileHits>,
    max_results: usize,
    flush_len: usize,
    flush_interval: Duration,
    cap_reached: Arc<AtomicBool>,
    cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
    on_batch: &mut dyn FnMut(Vec<ContentHit>),
) -> (usize, bool) {
    let mut early: BTreeMap<usize, Vec<ContentHit>> = BTreeMap::new();
    let mut early_hits = 0usize;
    let mut next = 0usize;
    let mut batch: Vec<ContentHit> = Vec::new();
    let mut hit_count = 0usize;
    let mut deadline = Instant::now() + flush_interval;

    while !cancelled() {
        let timeout = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(timeout) {
            Ok(file) => {
                early_hits += file.hits.len();
                early.insert(file.index, file.hits);
                while let Some(hits) = early.remove(&next) {
                    next += 1;
                    early_hits -= hits.len();
                    let room = max_results - hit_count;
                    hit_count += hits.len().min(room);
                    batch.extend(hits.into_iter().take(room));
                    if hit_count >= max_results {
                        cap_reached.store(true, Ordering::Relaxed);
                        on_batch(batch);
                        return (hit_count, true);
                    }
                    if batch.len() >= flush_len {
                        on_batch(std::mem::take(&mut batch));
                        deadline = Instant::now() + flush_interval;
                    }
                }

                let room = max_results - hit_count;
                while let Some(last) = early.last_entry() {
                    let before_it = early_hits - last.get().len();
                    if before_it < room {
                        break;
                    }
                    last.remove();
                    early_hits = before_it;
                }
                if early_hits >= room {
                    cap_reached.store(true, Ordering::Relaxed);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !batch.is_empty() {
                    on_batch(std::mem::take(&mut batch));
                }
                deadline = Instant::now() + flush_interval;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if !batch.is_empty() {
                    on_batch(batch);
                }
                break;
            }
        }
    }

    (hit_count, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write(dir: &std::path::Path, rel: &str, body: &str) {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    /// Collects every batch into a flat list of hits, with the outcome.
    fn run(
        root: &std::path::Path,
        query: &str,
        limits: GrepLimits,
    ) -> (Vec<ContentHit>, GrepOutcome) {
        let hits = Arc::new(Mutex::new(Vec::new()));
        let sink_hits = hits.clone();
        let outcome = search_workspace_content(
            GrepRequest {
                root: root.to_path_buf(),
                left_out: None,
                query: query.to_string(),
                generation: 1,
            },
            limits,
            Arc::new(|| false),
            Box::new(move |batch| sink_hits.lock().unwrap().extend(batch)),
            None,
        )
        .unwrap();
        let collected = Arc::try_unwrap(hits).unwrap().into_inner().unwrap();
        (collected, outcome)
    }

    #[test]
    fn escape_literal_neutralizes_regex_metacharacters() {
        assert_eq!(escape_literal("a.b*c"), r"a\.b\*c");
        assert_eq!(escape_literal("fn main()"), r"fn main\(\)");
        assert_eq!(escape_literal("plain"), "plain");
    }

    #[test]
    fn finds_a_literal_match_with_line_number() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "a.rs", "one\nlet token = 1;\nthree");
        let (hits, outcome) = run(dir.path(), "token", GrepLimits::default());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "a.rs");
        assert_eq!(hits[0].line, 2);
        assert!(!outcome.cancelled);
        assert!(!outcome.truncated);
        assert_eq!(outcome.hit_count, 1);
    }

    #[test]
    fn query_is_matched_as_a_literal_not_a_regex() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "a.txt", "value a.c here\nvalue axc here");
        // "a.c" as a literal matches only the first line, not "axc".
        let (hits, _) = run(dir.path(), "a.c", GrepLimits::default());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 1);
    }

    #[test]
    fn gitignored_and_jotra_ignored_files_are_skipped() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), ".gitignore", "secret.txt\n");
        write(dir.path(), "secret.txt", "needle here");
        write(dir.path(), "node_modules/x.js", "needle here");
        write(dir.path(), "keep.rs", "needle here");
        let (hits, _) = run(dir.path(), "needle", GrepLimits::default());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "keep.rs");
    }

    #[test]
    fn dotfiles_are_searched() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), ".env", "SECRET=needle");
        let (hits, _) = run(dir.path(), "needle", GrepLimits::default());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, ".env");
    }

    #[test]
    fn binary_files_are_skipped() {
        let dir = TempDir::new().unwrap();
        let mut body = b"needle".to_vec();
        body.push(0);
        body.extend_from_slice(b"needle");
        fs::write(dir.path().join("blob.bin"), &body).unwrap();
        write(dir.path(), "text.txt", "needle");
        let (hits, _) = run(dir.path(), "needle", GrepLimits::default());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "text.txt");
    }

    /// A photo is told from its first bytes, so the rest of it stays unread.
    #[test]
    fn a_binary_file_is_left_after_its_first_bytes() {
        struct Counted {
            bytes: std::io::Cursor<Vec<u8>>,
            read: usize,
        }
        impl Read for &mut Counted {
            fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
                let read = self.bytes.read(into)?;
                self.read += read;
                Ok(read)
            }
        }
        let counted = |bytes: Vec<u8>| Counted {
            bytes: std::io::Cursor::new(bytes),
            read: 0,
        };

        let mut photo = counted([b"\xFF\xD8\xFF\xE0\x00".as_slice(), &[7; 100_000]].concat());
        assert!(read_within(&mut photo, 100_005, 1 << 20).is_none());
        assert!(
            photo.read <= BINARY_CHECK_BYTES,
            "{} bytes read",
            photo.read
        );

        let text = "needle\n".repeat(20_000).into_bytes();
        let mut note = counted(text.clone());
        assert_eq!(read_within(&mut note, 10, 1 << 20), Some(text.clone()));
        let mut note = counted(text.clone());
        assert_eq!(read_within(&mut note, 10, text.len() as u64 - 1), None);
        let mut short = counted(b"needle".to_vec());
        assert_eq!(read_within(&mut short, 6, 6), Some(b"needle".to_vec()));
        assert_eq!(read_within(std::io::empty(), 0, 6), Some(Vec::new()));
    }

    #[test]
    fn a_file_whose_bytes_are_elsewhere_is_counted_and_never_read() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "evicted.md", "needle in the cloud");
        write(dir.path(), "local.md", "needle here");
        let outcome = run_search(
            GrepRequest {
                root: dir.path().to_path_buf(),
                left_out: None,
                query: "needle".to_string(),
                generation: 1,
            },
            GrepLimits::default(),
            Arc::new(|| false),
            Box::new(|_| {}),
            None,
            FLUSH_LEN,
            FLUSH_INTERVAL,
            Arc::new(|path: &Path, _: &std::fs::Metadata| path.ends_with("evicted.md")),
        )
        .unwrap();
        assert_eq!(outcome.hit_count, 1, "the placeholder is not searched");
        assert_eq!(outcome.files_scanned, 1);
        assert_eq!(outcome.skipped_not_downloaded, 1);
    }

    #[test]
    fn oversize_files_are_skipped() {
        let dir = TempDir::new().unwrap();
        let big = format!("needle {}", "x".repeat(4096));
        write(dir.path(), "big.txt", &big);
        write(dir.path(), "small.txt", "needle");
        let limits = GrepLimits {
            max_file_bytes: 64,
            ..GrepLimits::default()
        };
        let (hits, _) = run(dir.path(), "needle", limits);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "small.txt");
    }

    #[test]
    fn long_matched_line_is_elided_not_dropped() {
        let dir = TempDir::new().unwrap();
        let line = format!("{} needle tail", "x".repeat(4000));
        write(dir.path(), "wide.txt", &line);
        let (hits, _) = run(dir.path(), "needle", GrepLimits::default());
        assert_eq!(hits.len(), 1, "the hit must not be dropped");
        let text: String = hits[0].snippet.iter().map(|s| s.text.as_str()).collect();
        assert!(text.contains("needle"));
        assert!(text.len() <= 512 + "…".len() * 2);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escaping_the_root_is_not_followed() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        write(outside.path(), "secret.txt", "needle outside");
        symlink(outside.path(), dir.path().join("link")).unwrap();
        write(dir.path(), "inside.txt", "needle inside");

        let (hits, _) = run(dir.path(), "needle", GrepLimits::default());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "inside.txt");
    }

    #[test]
    fn result_cap_reports_truncated() {
        let dir = TempDir::new().unwrap();
        for i in 0..20 {
            write(dir.path(), &format!("f{i}.txt"), "needle");
        }
        let limits = GrepLimits {
            max_results: 5,
            ..GrepLimits::default()
        };
        let (hits, outcome) = run(dir.path(), "needle", limits);
        assert_eq!(hits.len(), 5);
        assert!(outcome.truncated);
        assert!(!outcome.cancelled);
        assert_eq!(outcome.hit_count, 5);
    }

    #[test]
    fn a_folder_left_out_uses_up_nothing_of_the_cap() {
        let dir = TempDir::new().unwrap();
        for i in 0..20 {
            write(dir.path(), &format!("Notes/{i}.md"), "needle");
        }
        write(dir.path(), "Notes2/plan.md", "needle");
        write(dir.path(), "code/app.ts", "needle");
        let hits = Arc::new(Mutex::new(Vec::new()));
        let sink_hits = hits.clone();
        let outcome = search_workspace_content(
            GrepRequest {
                root: dir.path().to_path_buf(),
                left_out: Some(dir.path().join("Notes")),
                query: "needle".to_string(),
                generation: 1,
            },
            GrepLimits {
                max_results: 5,
                ..GrepLimits::default()
            },
            Arc::new(|| false),
            Box::new(move |batch| sink_hits.lock().unwrap().extend(batch)),
            None,
        )
        .unwrap();
        let collected: Vec<ContentHit> = Arc::try_unwrap(hits).unwrap().into_inner().unwrap();
        let paths: Vec<&str> = collected.iter().map(|hit| hit.path.as_str()).collect();
        assert_eq!(paths, vec!["Notes2/plan.md", "code/app.ts"]);
        assert_eq!(outcome.hit_count, 2);
        assert_eq!(outcome.files_scanned, 2);
        assert!(!outcome.truncated);
    }

    #[test]
    fn cancellation_mid_walk_stops_and_reports_cancelled() {
        let dir = TempDir::new().unwrap();
        for i in 0..200 {
            write(dir.path(), &format!("f{i}.txt"), "needle");
        }
        // Cancel after the first file is scanned.
        let seen = Arc::new(AtomicUsize::new(0));
        let seen_c = seen.clone();
        let cancelled: Arc<dyn Fn() -> bool + Send + Sync> =
            Arc::new(move || seen_c.fetch_add(1, Ordering::Relaxed) >= 1);
        let hits = Arc::new(Mutex::new(Vec::new()));
        let sink_hits = hits.clone();
        let outcome = search_workspace_content(
            GrepRequest {
                root: dir.path().to_path_buf(),
                left_out: None,
                query: "needle".to_string(),
                generation: 2,
            },
            GrepLimits::default(),
            cancelled,
            Box::new(move |batch| sink_hits.lock().unwrap().extend(batch)),
            None,
        )
        .unwrap();
        assert!(outcome.cancelled, "a cancelled walk must report cancelled");
        let collected = Arc::try_unwrap(hits).unwrap().into_inner().unwrap();
        assert!(
            collected.len() < 200,
            "cancellation must stop before every file is scanned, got {}",
            collected.len()
        );
    }

    #[test]
    fn scan_observer_reports_progress_and_can_stop_the_walk() {
        let dir = TempDir::new().unwrap();
        for i in 0..200 {
            write(dir.path(), &format!("f{i}.txt"), "needle");
        }
        // The observer runs inside the walk, so cancelling from it is seen on
        // the walk's next check rather than whenever another thread gets to run.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_observer = stop.clone();
        let counts = Arc::new(Mutex::new(Vec::new()));
        let counts_observer = counts.clone();
        let on_scanned: ScanObserver = Arc::new(move |scanned| {
            counts_observer.lock().unwrap().push(scanned);
            stop_observer.store(true, Ordering::SeqCst);
        });
        let stop_check = stop.clone();
        let cancelled: Arc<dyn Fn() -> bool + Send + Sync> =
            Arc::new(move || stop_check.load(Ordering::SeqCst));

        let outcome = search_workspace_content(
            GrepRequest {
                root: dir.path().to_path_buf(),
                left_out: None,
                query: "needle".to_string(),
                generation: 1,
            },
            GrepLimits::default(),
            cancelled,
            Box::new(|_| {}),
            Some(on_scanned),
        )
        .unwrap();

        assert!(outcome.cancelled);
        let counts = counts.lock().unwrap().clone();
        assert!(!counts.is_empty(), "the observer must see the walk");
        assert_eq!(counts.len(), outcome.files_scanned);
        assert!(
            outcome.files_scanned < 200,
            "the walk must stop early, scanned {}",
            outcome.files_scanned
        );
    }

    /// Forty files of very different lengths, so the threads that read them
    /// finish in another order than they started.
    #[test]
    fn a_files_hits_arrive_together_and_in_the_same_order_each_time() {
        let dir = TempDir::new().unwrap();
        for i in 0..40 {
            let filler = "nothing here\n".repeat(3_000 * (i % 4));
            write(
                dir.path(),
                &format!("d{}/f{i:02}.txt", i % 3),
                &format!("needle one\n{filler}needle two\n"),
            );
        }
        let order = || -> Vec<(String, u64)> {
            let (hits, _) = run(dir.path(), "needle", GrepLimits::default());
            hits.into_iter().map(|hit| (hit.path, hit.line)).collect()
        };

        let first = order();
        assert_eq!(first.len(), 80);
        let mut by_path = first.clone();
        by_path.sort();
        assert_eq!(first, by_path);
        for _ in 0..2 {
            assert_eq!(order(), first);
        }
    }

    #[test]
    fn the_hits_a_cap_keeps_are_the_first_ones() {
        let dir = TempDir::new().unwrap();
        for i in 0..40 {
            write(dir.path(), &format!("f{i:02}.txt"), &"needle\n".repeat(3));
        }
        let limits = GrepLimits {
            max_results: 7,
            ..GrepLimits::default()
        };
        for _ in 0..3 {
            let (hits, outcome) = run(dir.path(), "needle", limits);
            let order: Vec<(&str, u64)> = hits
                .iter()
                .map(|hit| (hit.path.as_str(), hit.line))
                .collect();
            assert_eq!(
                order,
                vec![
                    ("f00.txt", 1),
                    ("f00.txt", 2),
                    ("f00.txt", 3),
                    ("f01.txt", 1),
                    ("f01.txt", 2),
                    ("f01.txt", 3),
                    ("f02.txt", 1),
                ]
            );
            assert!(outcome.truncated);
        }
    }

    #[test]
    fn a_word_is_found_in_a_file_of_another_encoding() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("menu.txt"), b"caf\xE9").unwrap();
        fs::write(dir.path().join("other.txt"), b"cafe\n").unwrap();
        // "これは日本語のメモです" in Shift JIS, and the same text in UTF-16.
        fs::write(
            dir.path().join("sjis.txt"),
            b"memo\r\n\x82\xB1\x82\xEA\x82\xCD\x93\xFA\x96\x7B\x8C\xEA\x82\xCC\x83\x81\x83\x82\x82\xC5\x82\xB7\r\n",
        )
        .unwrap();
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(
                "これは日本語のメモです\n"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes),
            )
            .collect();
        fs::write(dir.path().join("utf16.txt"), utf16).unwrap();

        let (hits, _) = run(dir.path(), "café", GrepLimits::default());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "menu.txt");
        let shown: String = hits[0].snippet.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(shown, "café");

        let (hits, _) = run(dir.path(), "日本語", GrepLimits::default());
        let found: Vec<(&str, u64)> = hits
            .iter()
            .map(|hit| (hit.path.as_str(), hit.line))
            .collect();
        assert_eq!(found, vec![("sjis.txt", 2), ("utf16.txt", 1)]);

        let (hits, _) = run(dir.path(), "MEMO", GrepLimits::default());
        assert_eq!(hits.len(), 1, "a plain word in such a file is found too");
    }

    #[test]
    fn a_hit_is_on_the_line_the_editor_numbers() {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "build.log",
            "fetching 10%\r20%\r30%\r40%\nok\nerror: bison\n",
        );
        write(
            dir.path(),
            "mixed.txt",
            "one\rtwo needle\rneedle needle\r\n\r\nneedle\u{2028}needle",
        );

        let (hits, _) = run(dir.path(), "bison", GrepLimits::default());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 6);

        let (hits, _) = run(dir.path(), "needle", GrepLimits::default());
        let found: Vec<(u64, String)> = hits
            .iter()
            .map(|hit| {
                let shown = hit.snippet.iter().map(|s| s.text.as_str()).collect();
                (hit.line, shown)
            })
            .collect();
        assert_eq!(
            found,
            vec![
                (2, "two needle".to_string()),
                (3, "needle needle".to_string()),
                (5, "needle\u{2028}needle".to_string()),
            ]
        );
    }

    #[test]
    fn empty_query_scans_nothing() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "a.txt", "content");
        let (hits, outcome) = run(dir.path(), "   ", GrepLimits::default());
        assert!(hits.is_empty());
        assert_eq!(outcome.files_scanned, 0);
    }

    /// File number `index` with one hit in it.
    fn one_hit(index: usize) -> FileHits {
        FileHits {
            index,
            hits: vec![ContentHit {
                path: format!("{index}.txt"),
                line: 1,
                snippet: Vec::new(),
            }],
        }
    }

    #[test]
    fn collector_puts_files_back_in_order_and_ends_a_batch_with_a_file() {
        let (tx, rx) = mpsc::channel::<FileHits>();
        for index in [2, 0, 3, 1] {
            let mut file = one_hit(index);
            file.hits = vec![file.hits[0].clone(); 3];
            tx.send(file).unwrap();
        }
        drop(tx);
        let mut batches: Vec<Vec<String>> = Vec::new();
        let (hit_count, truncated) = run_collector(
            rx,
            1000,
            4,
            Duration::from_secs(3600),
            Arc::new(AtomicBool::new(false)),
            Arc::new(|| false),
            &mut |batch| batches.push(batch.into_iter().map(|hit| hit.path).collect()),
        );
        assert_eq!((hit_count, truncated), (12, false));
        let order: Vec<String> = batches.concat();
        let expected: Vec<String> = (0..4)
            .flat_map(|index| vec![format!("{index}.txt"); 3])
            .collect();
        assert_eq!(order, expected);
        for batch in &batches {
            assert_eq!(batch.len() % 3, 0, "a file is split over {batches:?}");
        }
    }

    /// The first file is the last to be read. What the others hold fills the cap
    /// long before, which ends the walk, and the hits are still the first ones.
    #[test]
    fn collector_ends_the_walk_when_later_files_fill_the_cap() {
        let (tx, rx) = mpsc::channel::<FileHits>();
        let cap_reached = Arc::new(AtomicBool::new(false));
        let (shown, outcome) = std::thread::scope(|scope| {
            let collector = scope.spawn({
                let cap_reached = Arc::clone(&cap_reached);
                move || {
                    let mut shown: Vec<String> = Vec::new();
                    let outcome = run_collector(
                        rx,
                        3,
                        32,
                        Duration::from_secs(3600),
                        cap_reached,
                        Arc::new(|| false),
                        &mut |batch| shown.extend(batch.into_iter().map(|hit| hit.path)),
                    );
                    (shown, outcome)
                }
            });
            for index in [5, 4, 2, 3, 1] {
                tx.send(one_hit(index)).unwrap();
            }
            let given_up = Instant::now() + Duration::from_secs(60);
            while !cap_reached.load(Ordering::Relaxed) && Instant::now() < given_up {
                std::thread::yield_now();
            }
            assert!(cap_reached.load(Ordering::Relaxed));
            tx.send(one_hit(0)).unwrap();
            drop(tx);
            collector.join().unwrap()
        });
        assert_eq!(outcome, (3, true));
        assert_eq!(shown, vec!["0.txt", "1.txt", "2.txt"]);
    }

    #[test]
    fn collector_batches_by_count_under_concurrent_producers() {
        // Four producers, 25 files of one hit each = 100 total. With a huge
        // interval, every flush is count-driven: batches of 32, 32, 32, then 4
        // at disconnect.
        let (tx, rx) = mpsc::channel::<FileHits>();
        let mut producers = Vec::new();
        for p in 0..4 {
            let tx = tx.clone();
            producers.push(std::thread::spawn(move || {
                for i in 0..25 {
                    tx.send(one_hit(p * 25 + i)).unwrap();
                }
            }));
        }
        drop(tx);

        let batches = Arc::new(Mutex::new(Vec::<usize>::new()));
        let batches_sink = batches.clone();
        let mut on_batch = move |batch: Vec<ContentHit>| {
            batches_sink.lock().unwrap().push(batch.len());
        };
        let (hit_count, truncated) = run_collector(
            rx,
            1000,
            32,
            Duration::from_secs(3600),
            Arc::new(AtomicBool::new(false)),
            Arc::new(|| false),
            &mut on_batch,
        );
        for producer in producers {
            producer.join().unwrap();
        }

        assert_eq!(hit_count, 100);
        assert!(!truncated);
        let sizes = batches.lock().unwrap().clone();
        assert_eq!(sizes.iter().sum::<usize>(), 100);
        // Every full batch is exactly 32; only the final flush is smaller.
        for (idx, &len) in sizes.iter().enumerate() {
            if idx + 1 < sizes.len() {
                assert_eq!(len, 32, "non-final batch {idx} was {len}");
            } else {
                assert!(len <= 32);
            }
        }
    }

    #[test]
    fn collector_flushes_partial_batch_on_disconnect() {
        let (tx, rx) = mpsc::channel::<FileHits>();
        for i in 0..5 {
            tx.send(one_hit(i)).unwrap();
        }
        drop(tx);
        let batches = Arc::new(Mutex::new(Vec::<usize>::new()));
        let batches_sink = batches.clone();
        let mut on_batch = move |batch: Vec<ContentHit>| {
            batches_sink.lock().unwrap().push(batch.len());
        };
        let (hit_count, _) = run_collector(
            rx,
            1000,
            32,
            Duration::from_secs(3600),
            Arc::new(AtomicBool::new(false)),
            Arc::new(|| false),
            &mut on_batch,
        );
        assert_eq!(hit_count, 5);
        assert_eq!(batches.lock().unwrap().clone(), vec![5]);
    }
}
