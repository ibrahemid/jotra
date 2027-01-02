-- Whether the person has been offered an unsaved text since it was typed
-- (ADR-044): a tab a launch handed it to has shown it, or a file they picked
-- holds it. A launch opens the closed tab of a note again for its text, and not
-- for one already offered. Text typed later is a new text, so it starts at 0.
ALTER TABLE unsaved_text ADD COLUMN offered INTEGER NOT NULL DEFAULT 0;
