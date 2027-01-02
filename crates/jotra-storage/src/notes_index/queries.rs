//! The reads.
//!
//! Each function takes the connection it reads through and, where a link has
//! to be resolved, the names it resolves against. [`NotesIndex`] reads the
//! names from its own connection per call; the store hands over the ones it
//! keeps in memory and reads through a connection no write holds.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use jotra_core::notes::links::{self, Resolution};
use jotra_core::notes::{self, snippet};
use jotra_core::search::{
    best_line, fold_for_search, holds_text, line_at, MarkedFragment, SearchAsk, SearchHit,
    SearchQuery, FRAGMENT_CUT, FRAGMENT_MATCH_CLOSE, FRAGMENT_MATCH_OPEN,
};
use jotra_core::workspace::file_search::{rank_keyed_file_hits, FileHit};
use rusqlite::{
    params, Connection, OptionalExtension, Params, Row, Transaction, TransactionBehavior,
};

use super::resolve::NameIndex;
use super::{
    file_name_of, folder_segment, is_note_file, root_prefix, schema, BacklinkCertainty,
    BacklinkRow, FolderIndexRow, GraphEdge, GraphNode, GraphRows, HeadingRow, IndexedBy, LinkRow,
    NoteFactsRow, NotesIndex,
};
use crate::errors::StorageResult;

/// How many tokens of a note the full-text index hands back around a match.
/// Enough for the line a match sits on, which is all a result shows.
const SNIPPET_TOKENS: i64 = 32;

/// How many bytes of text the word table cuts a snippet from. `snippet()`
/// weighs each match in a note against all the others, which takes seconds for
/// a common word in a megabyte.
const SNIPPET_MAX_BYTES: i64 = 32 * 1024;

/// One page of a search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPage {
    /// The hits of the page, best first.
    pub hits: Vec<SearchHit>,
    /// How many notes the whole search finds.
    pub total: usize,
}

/// A note a search found.
#[derive(Debug, Clone, Copy)]
struct Found<'q> {
    rowid: i64,
    /// The `MATCH` expression it was found by, when the word table alone found
    /// it. That table can then mark the match itself.
    words: Option<&'q str>,
}

/// Up to `limit` hits for `query` after the first `offset`, best first, each
/// carrying the note's path, name, matching line and a highlighted snippet,
/// with the number of notes the query finds.
///
/// The tables are asked for rowids, which give the page and the total together,
/// and only the notes on the page are read to be shown.
pub(crate) fn search_page(
    conn: &Connection,
    query: &SearchQuery,
    offset: usize,
    limit: usize,
) -> StorageResult<SearchPage> {
    at_one_moment(conn, |conn| {
        let found = notes_found(conn, query)?;
        let page: Vec<Found<'_>> = found.iter().skip(offset).take(limit).copied().collect();

        let mut hits = HashMap::with_capacity(page.len());
        for notes in page.chunk_by(|a, b| a.words == b.words) {
            hits.extend(hits_of(conn, notes, query)?);
        }
        Ok(SearchPage {
            hits: page
                .iter()
                .filter_map(|note| hits.remove(&note.rowid))
                .collect(),
            total: found.len(),
        })
    })
}

/// Total number of notes `query` finds.
pub(crate) fn search_count(conn: &Connection, query: &SearchQuery) -> StorageResult<usize> {
    at_one_moment(conn, |conn| Ok(notes_found(conn, query)?.len()))
}

/// [`search_page`] for a `MATCH` expression over the word table alone.
pub(crate) fn search_hits(
    conn: &Connection,
    query: &str,
    terms: &[String],
    offset: usize,
    limit: usize,
) -> StorageResult<Vec<SearchHit>> {
    let query = SearchQuery {
        asks: vec![SearchAsk {
            words: Some(query.to_string()),
            ..SearchAsk::default()
        }],
        unfinished: Vec::new(),
        terms: terms.to_vec(),
    };
    Ok(search_page(conn, &query, offset, limit)?.hits)
}

/// Runs `f` in one read transaction, so that a write between two of its
/// statements cannot make them disagree.
fn at_one_moment<R>(
    conn: &Connection,
    f: impl FnOnce(&Connection) -> StorageResult<R>,
) -> StorageResult<R> {
    if !conn.is_autocommit() {
        return f(conn);
    }
    let moment = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    let result = f(&moment)?;
    moment.commit()?;
    Ok(result)
}

/// The notes `query` finds, in the order they are listed: the ones that answer
/// its asks, and when there are none, the ones that answer it as unfinished.
fn notes_found<'q>(conn: &Connection, query: &'q SearchQuery) -> StorageResult<Vec<Found<'q>>> {
    let found = notes_answering(conn, &query.asks)?;
    if found.is_empty() {
        return notes_answering(conn, &query.unfinished);
    }
    Ok(found)
}

/// The notes that answer any of `asks`, each once, with the first it answers.
fn notes_answering<'q>(conn: &Connection, asks: &'q [SearchAsk]) -> StorageResult<Vec<Found<'q>>> {
    let mut seen: HashSet<i64> = HashSet::new();
    let mut found = Vec::new();
    for ask in asks {
        let rowids = answers(conn, ask, &seen)?;
        let only_words = ask.folded.is_none() && ask.short.is_none() && ask.holds.is_empty();
        let words = ask.words.as_deref().filter(|_| only_words);
        seen.extend(&rowids);
        found.extend(rowids.into_iter().map(|rowid| Found { rowid, words }));
    }
    Ok(found)
}

/// The notes that answer `ask` and are not in `seen`: by rank when the folded or
/// the word table is asked, and in the order they were indexed when only the
/// short one is, which keeps nothing to rank by.
///
/// The tables are asked which notes match first. Reading a note's text and
/// ranking it cost many times that, so both are left for the notes the ask adds.
fn answers(conn: &Connection, ask: &SearchAsk, seen: &HashSet<i64>) -> StorageResult<Vec<i64>> {
    let tables: Vec<(&str, &String)> = [
        ("files_short", &ask.short),
        ("files_fts", &ask.words),
        ("files_folded", &ask.folded),
    ]
    .into_iter()
    .filter_map(|(table, expression)| Some((table, expression.as_ref()?)))
    .collect();
    let ranking = tables.last().filter(|(table, _)| *table != "files_short");

    // Nothing is left out of what one table answers a search with.
    if let (1, true, true, Some((table, expression))) =
        (tables.len(), ask.holds.is_empty(), seen.is_empty(), ranking)
    {
        let sql = format!("SELECT rowid FROM {table} WHERE {table} MATCH ?1 ORDER BY rank");
        return rowids(conn, &sql, params![expression]);
    }

    let mut found: Option<Vec<i64>> = None;
    for (table, expression) in &tables {
        let sql = format!("SELECT rowid FROM {table} WHERE {table} MATCH ?1 ORDER BY rowid");
        let mut matches = rowids(conn, &sql, params![expression])?;
        match found {
            None => matches.retain(|rowid| !seen.contains(rowid)),
            Some(found) => matches.retain(|rowid| found.binary_search(rowid).is_ok()),
        }
        if matches.is_empty() {
            return Ok(matches);
        }
        found = Some(matches);
    }
    let mut found = found.unwrap_or_default();
    if !ask.holds.is_empty() {
        let held = notes_holding(conn, &found, &ask.holds)?;
        found.retain(|rowid| held.contains(rowid));
    }

    let Some((table, expression)) = ranking.filter(|_| found.len() > 1) else {
        return Ok(found);
    };
    // Without the `+`, the table ranks every match before the list leaves any out.
    let sql = format!(
        "SELECT rowid FROM {table}
          WHERE {table} MATCH ?1 AND +rowid IN (SELECT value FROM json_each(?2))
          ORDER BY +rank, rowid"
    );
    rowids(conn, &sql, params![expression, rowid_list(&found)])
}

fn rowids(conn: &Connection, sql: &str, params: impl Params) -> StorageResult<Vec<i64>> {
    let mut statement = conn.prepare_cached(sql)?;
    let rowids = statement.query_map(params, |row| row.get(0))?;
    Ok(rowids.collect::<Result<_, _>>()?)
}

/// The notes among `rowids` whose name or text holds every one of `typed`
/// ([`holds_text`]). Each is read once, in place.
fn notes_holding(
    conn: &Connection,
    rowids: &[i64],
    typed: &[String],
) -> StorageResult<HashSet<i64>> {
    let mut statement = conn.prepare_cached(
        "SELECT rowid, name, content FROM files_fts
          WHERE rowid IN (SELECT value FROM json_each(?1))",
    )?;
    let held = statement.query_map(params![rowid_list(rowids)], |row| {
        let (name, text) = (row.get_ref(1)?.as_str()?, row.get_ref(2)?.as_str()?);
        let holds = typed
            .iter()
            .all(|typed| holds_text(name, typed) || holds_text(text, typed));
        Ok(holds.then_some(row.get::<_, i64>(0)?))
    })?;
    Ok(held
        .filter_map(Result::transpose)
        .collect::<Result<_, _>>()?)
}

/// The hits of `notes`, by rowid, which all answered the same ask.
///
/// The word table marks each word of a search wherever it stands. That shows a
/// search of one word in a note that is not long. Else the line with most of the
/// words on it is looked for in the note's text, and the table is asked there too
/// when none of them stands in it as it was typed, as `1.2.0` does not where a
/// note says `1, 2, 0`.
fn hits_of(
    conn: &Connection,
    notes: &[Found<'_>],
    query: &SearchQuery,
) -> StorageResult<HashMap<i64, SearchHit>> {
    let mut rowids: Vec<i64> = notes.iter().map(|note| note.rowid).collect();
    let words = notes.first().and_then(|note| note.words);
    let mut hits = HashMap::with_capacity(rowids.len());
    if let Some(expression) = words.filter(|_| query.is_one_word()) {
        let long = long_notes(conn, &rowids)?;
        rowids.retain(|rowid| !long.contains(rowid));
        hits = word_hits(conn, expression, &rowids, &query.terms)?;
        rowids = long;
    }

    let mut unplaced = Vec::new();
    read_notes(conn, &rowids, |note| {
        let hit = note.hit(&query.terms);
        if hit.line.is_none() {
            unplaced.push(note.rowid);
        }
        hits.insert(note.rowid, hit);
    })?;
    if let Some(expression) = words.filter(|_| !unplaced.is_empty()) {
        let marked = word_hits(conn, expression, &unplaced, &query.terms)?;
        hits.extend(marked.into_iter().filter(|(_, hit)| hit.shows_a_word()));
    }
    Ok(hits)
}

/// Those of `rowids` whose text is longer than a snippet is cut from.
fn long_notes(conn: &Connection, rowids: &[i64]) -> StorageResult<Vec<i64>> {
    let mut statement = conn.prepare_cached(
        "SELECT x.rowid FROM files_fts x
          WHERE x.rowid IN (SELECT value FROM json_each(?1))
            AND octet_length(x.content) > ?2",
    )?;
    let long = statement.query_map(params![rowid_list(rowids), SNIPPET_MAX_BYTES], |row| {
        row.get(0)
    })?;
    Ok(long.collect::<Result<_, _>>()?)
}

/// The hits of the notes at `rowids`, which the word table found by
/// `expression`, by rowid.
///
/// The snippet is cut by the table itself (`snippet()`), which marks the
/// matches with the tokenizer that found them. The marks are bytes UTF-8 never
/// uses ([`jotra_core::search::FRAGMENT_CUT`] and the two beside it), so no
/// note's text can be mistaken for one, and the fragment is read as bytes
/// rather than as text.
///
/// `snippet()` only works in the query that matched, so the expression is
/// asked again. The `+` keeps the rowids out of the match: looked up one at a
/// time, each would read the prefix of every word in it again.
fn word_hits(
    conn: &Connection,
    expression: &str,
    rowids: &[i64],
    terms: &[String],
) -> StorageResult<HashMap<i64, SearchHit>> {
    let mut statement = conn.prepare_cached(
        "SELECT x.rowid, f.path, x.name, x.content,
                CAST(snippet(files_fts, 1, ?4, ?5, ?6, ?3) AS BLOB)
           FROM files_fts x
          CROSS JOIN files f ON f.rowid = x.rowid
          WHERE files_fts MATCH ?1
            AND +x.rowid IN (SELECT value FROM json_each(?2))",
    )?;
    let hits = statement.query_map(
        params![
            expression,
            rowid_list(rowids),
            SNIPPET_TOKENS,
            [FRAGMENT_MATCH_OPEN].as_slice(),
            [FRAGMENT_MATCH_CLOSE].as_slice(),
            [FRAGMENT_CUT].as_slice(),
        ],
        |row| {
            let name: String = row.get(2)?;
            let fragment = MarkedFragment::read(row.get_ref(4)?.as_blob()?);
            let line = fragment_line(row.get_ref(3)?.as_str()?, &fragment);
            // A note has no buffer id until something opens it. The adapter
            // fills one in for a note that is already a tab; the path is what
            // opens the rest.
            let mut hit = fragment.into_hit(&name, line, terms);
            hit.path = Some(row.get(1)?);
            Ok((row.get(0)?, hit))
        },
    )?;
    Ok(hits.collect::<Result<_, _>>()?)
}

/// The 1-based line of a note that the first match in `fragment` is on, or
/// `None` when nothing in it matched or the note's `text` does not hold it.
fn fragment_line(text: &str, fragment: &MarkedFragment) -> Option<u32> {
    let first = fragment.first_match()?;
    let start = text.find(&fragment.text)?;
    let (into, _) = fragment.text.char_indices().nth(first)?;
    Some(line_at(text, start + into))
}

/// `rowids` as the JSON array a statement reads with `json_each`.
fn rowid_list(rowids: &[i64]) -> String {
    let rowids: Vec<String> = rowids.iter().map(i64::to_string).collect();
    format!("[{}]", rowids.join(","))
}

/// A note as the index holds it.
struct NoteText<'a> {
    rowid: i64,
    path: &'a str,
    name: &'a str,
    /// The text as it was written.
    text: &'a str,
    /// The text as search reads it ([`fold_for_search`]).
    folded: Cow<'a, str>,
}

impl NoteText<'_> {
    /// The hit for the note, as its text shows it best.
    fn hit(&self, terms: &[String]) -> SearchHit {
        let (fragment, line) = shown(self.text, &self.folded, terms);
        let mut hit = fragment.into_hit(self.name, line, terms);
        hit.path = Some(self.path.to_string());
        hit
    }
}

/// What a hit shows of a note's `text`, and the line that is on: the line of
/// `folded`, the same text as search reads it, with the most of `terms` on it
/// ([`best_line`]), cut from the text as it was written, so Arabic shows its
/// harakat and its letters as they are. The folded line stands in for a line
/// the text does not match on, and the note's opening for a match in the name
/// alone.
fn shown(text: &str, folded: &str, terms: &[String]) -> (MarkedFragment, Option<u32>) {
    let line = best_line(folded, terms);
    let fragment = line.and_then(|line| {
        MarkedFragment::from_folded_line(text, line, terms)
            .or_else(|| MarkedFragment::from_folded_line(folded, line, terms))
    });
    match fragment {
        Some(fragment) => (fragment, line),
        None => (MarkedFragment::opening(text), None),
    }
}

/// Gives `f` the note at each of `rowids`, in the order of the rowids. A note is
/// read in place, so only what `f` keeps of it is copied.
fn read_notes(
    conn: &Connection,
    rowids: &[i64],
    mut f: impl FnMut(NoteText<'_>),
) -> StorageResult<()> {
    let mut statement = conn.prepare_cached(
        "SELECT x.rowid, f.path, x.name, x.content, y.content
           FROM files_fts x
          CROSS JOIN files f ON f.rowid = x.rowid
           LEFT JOIN files_folded y ON y.rowid = x.rowid
          WHERE x.rowid IN (SELECT value FROM json_each(?1))",
    )?;
    let mut rows = statement.query(params![rowid_list(rowids)])?;
    while let Some(row) = rows.next()? {
        f(read_note(row)?);
    }
    Ok(())
}

fn read_note<'a>(row: &'a Row<'_>) -> rusqlite::Result<NoteText<'a>> {
    let text = row.get_ref(3)?.as_str()?;
    Ok(NoteText {
        rowid: row.get(0)?,
        path: row.get_ref(1)?.as_str()?,
        name: row.get_ref(2)?.as_str()?,
        text,
        folded: match row.get_ref(4)?.as_str_or_null()? {
            Some(folded) => Cow::Borrowed(folded),
            None => fold_for_search(text),
        },
    })
}

/// Total number of notes matching `query`, independent of any result limit.
pub(crate) fn count(conn: &Connection, query: &str) -> StorageResult<usize> {
    let total: i64 = conn.query_row(
        "SELECT count(*) FROM files_fts WHERE files_fts MATCH ?1",
        params![query],
        |row| row.get(0),
    )?;
    Ok(total as usize)
}

/// Up to `limit` ranked name-only hits, for quick open and `[[` completion.
///
/// Ranked by the same subsequence scorer the workspace file palette uses, so
/// a prefix of a note's name outranks a match in the middle of one and the
/// two surfaces order their results the same way.
///
/// A note is findable by its name and by where it sits inside `notes_root`,
/// never by the folders above it: rows are keyed by absolute path, so ranking
/// that key would let a query reach every note through the letters of the home
/// directory. What is ranked is the path under the root, spelled with forward
/// slashes so the order two notes come back in is the same on every platform,
/// and each hit still carries the index key the caller opens. A row outside
/// the root (a folder that moved while the walk was retired) is ranked on its
/// name alone.
///
/// The candidates are the names the index already holds in memory, so a
/// keystroke reads no table (RC-34). `prefix` is the root's key
/// ([`root_prefix`]), worked out by a caller who holds no lock: the disk is
/// asked for it, and one that does not answer would keep every writer of the
/// names waiting.
pub(crate) fn search_names(
    names: &NameIndex,
    query: &str,
    prefix: &str,
    limit: usize,
) -> Vec<FileHit> {
    let candidates: Vec<(&str, String, &str)> = names
        .paths()
        .map(|path| {
            let name = file_name_of(path);
            let relative = match path.strip_prefix(prefix) {
                Some(rest) => rest.replace('\\', "/"),
                None => name.to_string(),
            };
            (path, relative, name)
        })
        .collect();

    rank_keyed_file_hits(
        query,
        candidates
            .iter()
            .map(|(path, relative, name)| (*path, relative.as_str(), *name)),
        limit,
    )
}

/// Every indexed path, in byte order.
pub(crate) fn note_paths(names: &NameIndex) -> Vec<String> {
    let mut paths: Vec<String> = names.paths().map(str::to_string).collect();
    paths.sort_unstable();
    paths
}

/// Every link written in the note at `path`.
pub(crate) fn links_from(conn: &Connection, path: &str) -> StorageResult<Vec<LinkRow>> {
    link_rows(
        conn,
        "SELECT from_path, to_target, to_path, kind, line, col FROM links
          WHERE from_path = ?1 ORDER BY line, col",
        path,
    )
}

/// Every link that resolved to the note at `path`, through the index on
/// `links(to_path)`.
pub(crate) fn links_to(conn: &Connection, path: &str) -> StorageResult<Vec<LinkRow>> {
    link_rows(
        conn,
        "SELECT from_path, to_target, to_path, kind, line, col FROM links
          WHERE to_path = ?1 ORDER BY from_path, line, col",
        path,
    )
}

/// Runs a one-parameter query over `links`.
fn link_rows(conn: &Connection, sql: &str, value: &str) -> StorageResult<Vec<LinkRow>> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt
        .query_map(params![value], |row| {
            Ok(LinkRow {
                from_path: row.get(0)?,
                to_target: row.get(1)?,
                to_path: row.get(2)?,
                kind: row.get(3)?,
                line: row.get::<_, i64>(4)? as u32,
                col: row.get::<_, i64>(5)? as u32,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The notes that link to the note at `path`, each link with the sentence it
/// sits in (spec L2).
///
/// Three kinds of link name a note and only two of them belong here. A link
/// that resolved to `path` is a backlink. A link that names `path` and one
/// other note picks neither, so it is a backlink of both, marked
/// [`BacklinkCertainty::Ambiguous`]. A link that resolved to a *different*
/// note of the same name, and a link that resolved to nothing at all, are
/// backlinks of no note: the first belongs to the note it reached and the
/// second to none.
///
/// The snippet is cut from the text `files_fts` holds, so no note is read off
/// disk to answer this and a placeholder is not materialised by a list being
/// opened. A note indexed by name alone therefore links to nothing: indexing
/// it drops the facts derived from its text, the links among them, and it
/// leaves every list until something downloads it.
pub(crate) fn backlinks(
    conn: &Connection,
    names: &NameIndex,
    path: &str,
) -> StorageResult<Vec<BacklinkRow>> {
    let (resolved, unresolved) = backlink_rows(conn, path)?;
    let ambiguous = ambiguous_for(names, path, unresolved);
    describe_backlinks(conn, resolved, ambiguous)
}

/// The links that resolved to `path`, through the index on `links(to_path)`,
/// and the links that name it and reached no one note, through the index on
/// `links(name_key)` (migration 045). Neither read scans the folder's links
/// (RC-34).
pub(crate) fn backlink_rows(
    conn: &Connection,
    path: &str,
) -> StorageResult<(Vec<LinkRow>, Vec<LinkRow>)> {
    let resolved = links_to(conn, path)?;
    let keys = links::candidate_name_keys(path);
    let mut unresolved = Vec::new();
    for (at, key) in keys.iter().enumerate() {
        if keys[..at].contains(key) {
            continue;
        }
        unresolved.extend(link_rows(
            conn,
            "SELECT from_path, to_target, to_path, kind, line, col FROM links
              WHERE name_key = ?1 AND to_path IS NULL ORDER BY from_path, line, col",
            key,
        )?);
    }
    Ok((resolved, unresolved))
}

/// The links among `unresolved` that name `path` and at least one other note,
/// each with the other notes it might mean.
///
/// Stored targets are read the way every resolution pass reads them, so an
/// ambiguous link is listed under the same notes the editor offers to open.
pub(crate) fn ambiguous_for(
    names: &NameIndex,
    path: &str,
    unresolved: Vec<LinkRow>,
) -> Vec<(LinkRow, Vec<String>)> {
    let mut found = Vec::new();
    for row in unresolved {
        let target = links::stored_target(&row.to_target);
        if let Resolution::Ambiguous(candidates) = names.resolve(&target, &row.from_path) {
            if candidates.iter().any(|candidate| candidate == path) {
                // The list the row is shown under is the one note it is
                // already filed against, so what it carries is the others.
                let others = candidates
                    .into_iter()
                    .filter(|candidate| candidate != path)
                    .collect();
                found.push((row, others));
            }
        }
    }
    found
}

/// Orders the backlinks of one note and attaches the linking note's name, the
/// link's alias and its sentence to each, reading each linking note's text
/// once however many links it holds.
pub(crate) fn describe_backlinks(
    conn: &Connection,
    resolved: Vec<LinkRow>,
    ambiguous: Vec<(LinkRow, Vec<String>)>,
) -> StorageResult<Vec<BacklinkRow>> {
    let mut found: Vec<(LinkRow, BacklinkCertainty, Vec<String>)> = resolved
        .into_iter()
        .map(|row| (row, BacklinkCertainty::Resolved, Vec::new()))
        .chain(
            ambiguous
                .into_iter()
                .map(|(row, others)| (row, BacklinkCertainty::Ambiguous, others)),
        )
        .collect();
    found.sort_by(|(left, ..), (right, ..)| {
        (&left.from_path, left.line, left.col).cmp(&(&right.from_path, right.line, right.col))
    });

    let mut described = Vec::with_capacity(found.len());
    let mut start = 0usize;
    while start < found.len() {
        let from_path = found[start].0.from_path.clone();
        let end = found[start..]
            .iter()
            .position(|(row, ..)| row.from_path != from_path)
            .map_or(found.len(), |offset| start + offset);

        let content = note_text(conn, &from_path)?;
        // Taken from the path, not from the indexed name: the path is the
        // note's identity and is spelled the same on every row.
        let from_name = notes::note_display_name(&from_path);
        // The same parser that wrote the rows, so the alias and the row can
        // never disagree about which link is which.
        let scanned = links::scan(&content);
        for (row, certainty, candidates) in &found[start..end] {
            let written = scanned
                .iter()
                .find(|link| link.line == row.line && link.col == row.col);
            described.push(BacklinkRow {
                from_path: from_path.clone(),
                from_name: from_name.clone(),
                to_target: row.to_target.clone(),
                alias: written.and_then(|link| link.alias.clone()),
                kind: row.kind.clone(),
                line: row.line,
                col: row.col,
                context: written
                    .map(|link| snippet::sentence_at(&content, link.byte_range.start))
                    .unwrap_or_default(),
                certainty: *certainty,
                candidates: candidates.clone(),
            });
        }
        start = end;
    }
    Ok(described)
}

/// The indexed text of the note at `path`: empty when the index holds the note
/// by name alone, and empty when it does not hold it at all.
fn note_text(conn: &Connection, path: &str) -> StorageResult<String> {
    let text: Option<String> = conn
        .prepare_cached(
            "SELECT x.content FROM files_fts x
             JOIN files f ON f.rowid = x.rowid
             WHERE f.path = ?1",
        )?
        .query_row(params![path], |row| row.get(0))
        .optional()?;
    Ok(text.unwrap_or_default())
}

/// Everything the index holds about the note at `path`.
pub(crate) fn facts(conn: &Connection, path: &str) -> StorageResult<NoteFactsRow> {
    Ok(NoteFactsRow {
        links: links_from(conn, path)?,
        properties: property_rows(conn, path)?,
        tags: tag_rows(conn, path)?,
        headings: heading_rows(conn, path)?,
    })
}

/// The note's frontmatter properties, each value as the JSON it is stored as,
/// in the order they were written.
fn property_rows(conn: &Connection, path: &str) -> StorageResult<Vec<(String, String)>> {
    let mut stmt = conn
        .prepare_cached("SELECT key, value_json FROM properties WHERE path = ?1 ORDER BY rowid")?;
    let rows = stmt
        .query_map(params![path], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The note's tags with the line each is on.
fn tag_rows(conn: &Connection, path: &str) -> StorageResult<Vec<(String, u32)>> {
    let mut stmt =
        conn.prepare_cached("SELECT tag, line FROM tags WHERE path = ?1 ORDER BY line, rowid")?;
    let rows = stmt
        .query_map(params![path], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u32))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The note's headings, in document order.
fn heading_rows(conn: &Connection, path: &str) -> StorageResult<Vec<HeadingRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT level, text, line, slug FROM headings WHERE path = ?1 ORDER BY line, rowid",
    )?;
    let rows = stmt
        .query_map(params![path], |row| {
            Ok(HeadingRow {
                level: row.get::<_, i64>(0)? as u8,
                text: row.get(1)?,
                line: row.get::<_, i64>(2)? as u32,
                slug: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// How much of the note at `path` the index holds, or `None` when it holds no
/// row for it at all.
pub(crate) fn indexed_by(conn: &Connection, path: &str) -> StorageResult<Option<IndexedBy>> {
    let value: Option<String> = conn
        .prepare_cached("SELECT indexed_by FROM files WHERE path = ?1")?
        .query_row(params![path], |row| row.get(0))
        .optional()?;
    Ok(value.map(|value| IndexedBy::from_stored(&value)))
}

/// Every tag the index holds, with the number of notes carrying each, most
/// carried first.
pub(crate) fn all_tags(conn: &Connection) -> StorageResult<Vec<(String, usize)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT tag, COUNT(DISTINCT path) AS notes FROM tags
         GROUP BY tag ORDER BY notes DESC, tag ASC",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Every note carrying `tag` or a tag under it, in path order.
pub(crate) fn paths_for_tag(conn: &Connection, tag: &str) -> StorageResult<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT tags.path FROM tags
           JOIN files ON files.path = tags.path
          WHERE tags.tag = ?1
             OR substr(tags.tag, 1, length(?1) + 1) = ?1 || '/'
          ORDER BY tags.path",
    )?;
    let rows = stmt
        .query_map(params![tag.to_lowercase()], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Every note in the folder and every resolved link among them.
pub(crate) fn graph(conn: &Connection, notes_root: &Path) -> StorageResult<GraphRows> {
    let prefix = root_prefix(notes_root);
    let mut stmt = conn.prepare_cached("SELECT path FROM files ORDER BY path")?;
    let nodes = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|path| is_note_file(path))
        .map(|path| GraphNode {
            name: notes::note_display_name(&path),
            folder: folder_segment(&path, &prefix),
            path,
        })
        .collect::<Vec<_>>();

    let known: HashSet<&str> = nodes.iter().map(|node| node.path.as_str()).collect();
    let mut stmt = conn.prepare_cached(
        "SELECT from_path, to_path, COUNT(*) FROM links
          WHERE to_path IS NOT NULL AND to_path <> from_path
          GROUP BY from_path, to_path
          ORDER BY from_path, to_path",
    )?;
    let edges = stmt
        .query_map([], |row| {
            Ok(GraphEdge {
                from_path: row.get(0)?,
                to_path: row.get(1)?,
                count: row.get::<_, i64>(2)? as usize,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|edge| {
            known.contains(edge.from_path.as_str()) && known.contains(edge.to_path.as_str())
        })
        .collect();

    Ok(GraphRows { nodes, edges })
}

/// Every indexed file, with the facts the folder index lists for it.
///
/// Five reads, each over one table, joined here by path: a folder of thousands
/// of files is five statements rather than five per file.
pub(crate) fn folder_index(conn: &Connection) -> StorageResult<Vec<FolderIndexRow>> {
    use std::collections::HashMap;

    let mut stmt = conn.prepare_cached("SELECT path, size FROM files ORDER BY path")?;
    let mut rows = stmt
        .query_map([], |row| {
            Ok(FolderIndexRow {
                path: row.get(0)?,
                bytes: row.get::<_, i64>(1)?.max(0) as u64,
                title: None,
                tags: Vec::new(),
                links: Vec::new(),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let at: HashMap<String, usize> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| (row.path.clone(), index))
        .collect();

    let mut stmt = conn.prepare_cached(
        "SELECT path, value_json FROM properties WHERE lower(key) = 'title' ORDER BY rowid",
    )?;
    for pair in stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (path, value) = pair?;
        let Some(&index) = at.get(&path) else {
            continue;
        };
        if rows[index].title.is_some() {
            continue;
        }
        if let Ok(serde_json::Value::String(title)) = serde_json::from_str(&value) {
            if !title.trim().is_empty() {
                rows[index].title = Some(title.trim().to_string());
            }
        }
    }

    let mut stmt =
        conn.prepare_cached("SELECT path, text FROM headings ORDER BY path, line, rowid")?;
    for pair in stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (path, text) = pair?;
        let Some(&index) = at.get(&path) else {
            continue;
        };
        if rows[index].title.is_none() && !text.trim().is_empty() {
            rows[index].title = Some(text.trim().to_string());
        }
    }

    let mut stmt = conn.prepare_cached("SELECT path, tag FROM tags ORDER BY path, line, rowid")?;
    for pair in stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (path, tag) = pair?;
        let Some(&index) = at.get(&path) else {
            continue;
        };
        if !rows[index].tags.contains(&tag) {
            rows[index].tags.push(tag);
        }
    }

    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT from_path, to_path FROM links
          WHERE to_path IS NOT NULL AND to_path <> from_path
          ORDER BY from_path, to_path",
    )?;
    for pair in stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (from, to) = pair?;
        let Some(&index) = at.get(&from) else {
            continue;
        };
        rows[index].links.push(to);
    }

    Ok(rows)
}

/// The line the heading `slug` is on in the note at `path`, or `None` when the
/// note has no such heading.
pub(crate) fn heading_line(
    conn: &Connection,
    path: &str,
    slug: &str,
) -> StorageResult<Option<u32>> {
    let line: Option<i64> = conn
        .prepare_cached("SELECT line FROM headings WHERE path = ?1 AND slug = ?2 LIMIT 1")?
        .query_row(params![path, slug], |row| row.get(0))
        .optional()?;
    Ok(line.map(|line| line as u32))
}

impl NotesIndex<'_> {
    /// Up to `limit` ranked content hits, each carrying the note's path, name,
    /// matching line and a highlighted snippet. See [`search_hits`].
    pub fn search_hits(
        &self,
        query: &str,
        terms: &[String],
        limit: usize,
    ) -> StorageResult<Vec<SearchHit>> {
        search_hits(self.conn, query, terms, 0, limit)
    }

    /// Total number of notes matching `query`, independent of any result
    /// limit, so the UI can report "N of M" honestly.
    pub fn count(&self, query: &str) -> StorageResult<usize> {
        count(self.conn, query)
    }

    /// Up to `limit` hits for a planned search
    /// ([`jotra_core::search::plan_search`]), best first. See [`search_page`].
    pub fn search(&self, query: &SearchQuery, limit: usize) -> StorageResult<Vec<SearchHit>> {
        Ok(search_page(self.conn, query, 0, limit)?.hits)
    }

    /// Total number of notes a planned search matches.
    pub fn search_count(&self, query: &SearchQuery) -> StorageResult<usize> {
        search_count(self.conn, query)
    }

    /// Up to `limit` ranked name-only hits under `notes_root`, for quick open.
    /// See [`search_names`].
    pub fn search_names(
        &self,
        query: &str,
        notes_root: &Path,
        limit: usize,
    ) -> StorageResult<Vec<FileHit>> {
        Ok(search_names(
            &NameIndex::load(self.conn)?,
            query,
            &root_prefix(notes_root),
            limit,
        ))
    }

    /// Every indexed path with the size and mtime it was indexed at, for
    /// reconciliation.
    pub fn snapshot(&self) -> StorageResult<Vec<(String, u64, i64)>> {
        schema::snapshot(self.conn)
    }

    /// Every link written in the note at `path`.
    pub fn links_from(&self, path: &str) -> StorageResult<Vec<LinkRow>> {
        links_from(self.conn, path)
    }

    /// Every link that resolved to the note at `path`.
    ///
    /// An unresolved link and an ambiguous one are absent by construction:
    /// their `to_path` is `NULL`, which is the honest record of a link that
    /// points at no one note. [`NotesIndex::backlinks`] adds the ambiguous
    /// ones back, flagged, because a link that might mean this note is a fact
    /// about this note.
    pub fn links_to(&self, path: &str) -> StorageResult<Vec<LinkRow>> {
        links_to(self.conn, path)
    }

    /// The notes that link to the note at `path`, each link with the sentence
    /// it sits in. See [`backlinks`].
    pub fn backlinks(&self, path: &str) -> StorageResult<Vec<BacklinkRow>> {
        backlinks(self.conn, &NameIndex::load(self.conn)?, path)
    }

    /// Everything the index holds about the note at `path`.
    pub fn facts(&self, path: &str) -> StorageResult<NoteFactsRow> {
        facts(self.conn, path)
    }

    /// How much of the note at `path` the index holds, or `None` when it holds
    /// no row for it at all.
    ///
    /// The three answers a caller needs are `None` (not indexed),
    /// `Some(IndexedBy::Name)` (the row carries the file's name and nothing
    /// else, so its links, properties and tags are empty because nothing was
    /// read) and `Some(IndexedBy::Content)` (empty means empty). Without this
    /// the first two are indistinguishable from the third.
    pub fn indexed_by(&self, path: &str) -> StorageResult<Option<IndexedBy>> {
        indexed_by(self.conn, path)
    }

    /// Every tag the index holds, with the number of notes carrying each.
    ///
    /// Tags come back as the `tags` table stores them, without the leading
    /// `#`, which is also what [`NoteFactsRow::tags`] carries. Ordered by note
    /// count descending, then by tag, so the folder's common tags come first
    /// and the order is stable between two calls over the same rows. A note
    /// tagged twice with the same tag counts once.
    pub fn all_tags(&self) -> StorageResult<Vec<(String, usize)>> {
        all_tags(self.conn)
    }

    /// Every note carrying `tag` or a tag under it, in path order.
    ///
    /// `project` answers with the notes carrying `#project`, `#project/alpha`
    /// and `#project/alpha/x`; `project/alpha` answers with its own subtree.
    /// That is what lets the tag list show each tag once under its parent and
    /// a parent row filter its whole family. A sibling that merely shares a
    /// prefix (`projects`, `project-x`) is outside the family, which is why
    /// the prefix test is a `substr` against `tag || '/'` and not a `LIKE`: a
    /// `_` inside a tag is a character, never a wildcard. A note tagging
    /// itself twice comes back once.
    ///
    /// Case is folded on the way in, because it was folded on the way into the
    /// rows: `Project` and `project` are one tag, and asking with the casing a
    /// note was written in finds it (ADR-036).
    ///
    /// One statement, joined to `files` so a tag row left behind by a file the
    /// index no longer holds cannot name a note that is gone.
    pub fn paths_for_tag(&self, tag: &str) -> StorageResult<Vec<String>> {
        paths_for_tag(self.conn, tag)
    }

    /// Every note in the folder and every resolved link among them.
    ///
    /// One statement per table, never a query per note: a folder of five
    /// thousand notes is one read of `files` and one grouped read of `links`,
    /// which is what keeps a graph the user opens from costing what a walk
    /// costs.
    ///
    /// What is left out is as much of the answer as what is in it.
    ///
    /// - A link with no `to_path` is a link that reached no one note: it is
    ///   unresolved, or it is ambiguous and the resolver refused to pick
    ///   (ADR-034). Drawing it would draw a guess, so it is not an edge. The
    ///   note it was written in is still a node.
    /// - A note linking to itself is dropped: it is a loop on one node and it
    ///   says nothing about the folder's shape.
    /// - Links written more than once between the same pair collapse into
    ///   `count`, so a note referenced twelve times is one edge with a weight
    ///   rather than twelve lines drawn over each other.
    /// - Only Markdown files are nodes. The index also holds `.txt` and
    ///   `.text`, which are findable and openable but are plain text (ADR-041
    ///   §2), so an edge with either end outside the node set is dropped
    ///   rather than drawn to a node that is not there.
    pub fn graph(&self, notes_root: &Path) -> StorageResult<GraphRows> {
        graph(self.conn, notes_root)
    }

    /// Every indexed file with its title, tags, resolved links and length, in
    /// path order (ADR-052). Read on demand and written nowhere.
    pub fn folder_index(&self) -> StorageResult<Vec<FolderIndexRow>> {
        folder_index(self.conn)
    }

    /// Every indexed note a link naming `name` could mean, in byte order.
    ///
    /// The list [`Resolution::Ambiguous`] hands the user, and the input the
    /// resolver ranks. Nothing here picks one.
    pub fn candidate_paths(&self, name: &str) -> StorageResult<Vec<String>> {
        Ok(NameIndex::load(self.conn)?.candidate_paths(name))
    }

    /// Resolves `target` — the inside of a `[[…]]`, alias and heading
    /// included — as seen from the note at `from_path`.
    pub fn resolve_link(&self, from_path: &str, target: &str) -> StorageResult<Resolution> {
        let parsed = links::parse_wikilink(target);
        Ok(NameIndex::load(self.conn)?.resolve(&parsed, from_path))
    }

    /// The line the heading `slug` is on in the note at `path`, or `None` when
    /// the note has no such heading.
    ///
    /// A heading a link names but the note does not have leaves the link
    /// resolved and the heading unreported: the note still opens.
    pub fn heading_line(&self, path: &str, slug: &str) -> StorageResult<Option<u32>> {
        heading_line(self.conn, path, slug)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A match the note's own text cannot place keeps the text it was found in,
    /// and only a note with no match shows its opening.
    #[test]
    fn only_a_marked_fragment_with_no_line_is_kept_over_the_opening() {
        let terms = ["word".to_string()];
        let marked = MarkedFragment::read(
            &[
                b"a ".as_slice(),
                &[FRAGMENT_MATCH_OPEN],
                b"word",
                &[FRAGMENT_MATCH_CLOSE],
            ]
            .concat(),
        );
        assert_eq!(fragment_line("first\ra word", &marked), Some(2));
        assert_eq!(fragment_line("first", &marked), None);
        let hit = marked.into_hit("note.md", None, &terms);
        assert!(hit.snippet.iter().any(|run| run.matched), "{hit:?}");

        let (folded, line) = shown("first\nanother", "first\na word", &terms);
        assert_eq!((folded.text.as_str(), line), ("a word", Some(2)));
        assert!(folded.first_match().is_some());

        let (opening, line) = shown("\nfirst\na line", "\nfirst\na line", &terms);
        assert_eq!((opening.text.as_str(), line), ("first", None));
        assert!(opening.first_match().is_none());
    }

    #[test]
    fn a_hit_shows_the_line_as_it_was_written() {
        let text = "أول\rهذه مُلاحَظةٌ";
        let (fragment, line) = shown(text, &fold_for_search(text), &["ملاحظه".to_string()]);
        assert_eq!((fragment.text.as_str(), line), ("هذه مُلاحَظةٌ", Some(2)));
    }
}
