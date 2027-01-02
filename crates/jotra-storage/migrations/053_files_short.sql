-- The short search index. Finds in a note what files_fts and files_folded
-- cannot: a run of one or two Han, kana, Hangul or Arabic characters, which is
-- too short for a trigram, a symbol, which no tokenizer keeps, and the letters
-- a word starts with. jotra_core::search::short_pieces spells each piece of the
-- note's name and text as one word of letters and digits.
--
-- It answers which notes hold a piece and nothing else, so it keeps neither the
-- text (content) nor where a piece stands (detail). Joined to files on rowid,
-- like files_fts. The rows already indexed are filled from files_fts by
-- migrate_rows, so no note is read again.
CREATE VIRTUAL TABLE files_short USING fts5(
    pieces,
    content='',
    contentless_delete=1,
    detail=none
);
