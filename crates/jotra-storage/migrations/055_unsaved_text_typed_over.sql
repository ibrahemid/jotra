-- What an unsaved text was typed over (ADR-044): the SHA-256, in hex, of the
-- bytes the note's file held when its tab last read or wrote it. A launch that
-- hands the text back to its tab guards the next save with it, so a file that
-- changed since is not written over. NULL when it is not known: the note had no
-- file, nothing had read it yet, or an older version kept the text.
ALTER TABLE unsaved_text ADD COLUMN typed_over TEXT;
