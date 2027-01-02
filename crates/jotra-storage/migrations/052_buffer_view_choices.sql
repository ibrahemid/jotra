-- Wrapping and highlighting turned on (1) or off (0) for one file from the
-- status bar's file mode menu (ADR-022). NULL is no choice: the file's tier
-- and its longest line decide.

ALTER TABLE buffers ADD COLUMN wrap_choice INTEGER;
ALTER TABLE buffers ADD COLUMN highlight_choice INTEGER;
