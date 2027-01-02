-- How the editor panes were left: the tabs the right pane shows, the tab in
-- front in each, the pane with the focus and the divider's place (ADR-056).
-- It names tabs by the ids of their buffers, so it is kept in the database
-- they are in. One row, for the app's one window; layout is the JSON of
-- jotra_storage::pane_layout::StoredPanes.

CREATE TABLE pane_layout (
    id      INTEGER PRIMARY KEY CHECK(id = 1),
    layout  TEXT NOT NULL
);
