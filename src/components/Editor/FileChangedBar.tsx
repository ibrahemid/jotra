import { createEffect, createMemo, Show, untrack } from "solid-js";
import { resolveNoteChange } from "../../lib/note-actions";
import { useWindow } from "../WindowProvider/WindowProvider";
import type { ChangeChoice } from "../../types/buffer";
import type { PaneId } from "../../lib/pane-layout";
import Button from "../Button/Button";
import StatusIcon from "../Icon/StatusIcon";
import "./EditorBar.css";

/**
 * The bar a note carries when its file changed while the document held text
 * the file does not.
 *
 * It is a question, and it stays until it is answered: nothing is replaced,
 * nothing is written, and the queued save was dropped before it appeared. All
 * three answers keep both texts — the one that loses is written to its own
 * file first — so there is no wrong button here, only a slower way back.
 */
export default function FileChangedBar(props: { noteId: string | null; pane: PaneId }) {
  const win = useWindow();
  const ed = createMemo(() => win.editor.forPane(props.pane));
  // Both panes can ask at once, so the names their labels hang on differ.
  const textId = () => `file-changed-bar-text-${props.pane}`;
  const detailId = () => `file-changed-bar-detail-${props.pane}`;
  let firstAction: HTMLButtonElement | undefined;

  // Asked only while the editor is holding this note. A tab that is still
  // loading has its text nowhere but its file, and the file is the version
  // that changed, so there is no version of "mine" to keep yet. The question
  // appears the moment the document does.
  const changed = () => {
    const id = props.noteId;
    if (id === null || ed().currentBufferId() !== id) return null;
    return win.editor.isFileChangedOnDisk(id) ? id : null;
  };

  // The question is the reason the editor stopped, so it takes the focus that
  // was in the editor. Answering it hands the focus straight back, and
  // CodeMirror puts the cursor back where it was holding it. A save asked for
  // while the question is up brings the focus back here too, which is what
  // that keystroke means for this note. The pane without focus leaves the
  // keyboard where it is.
  createEffect(() => {
    win.editor.pendingChangeAnswer();
    if (changed() !== null && untrack(win.panes.focused) === props.pane) firstAction?.focus();
  });

  async function answer(id: string, choice: ChangeChoice) {
    await resolveNoteChange(id, choice);
    ed().focusEditor();
  }

  return (
    <Show when={changed()}>
      {(id) => (
        <div
          class="editor-bar file-changed-bar"
          role="alertdialog"
          aria-labelledby={textId()}
          aria-describedby={detailId()}
        >
          <StatusIcon tone="question" />
          <div class="editor-bar-text">
            <p class="editor-bar-heading" id={textId()}>
              This file changed on disk.
            </p>
            <p class="editor-bar-heading editor-bar-note" id={detailId()}>
              Whichever you don't keep is saved beside it as a copy.
            </p>
          </div>
          <div class="editor-bar-actions">
            <Button ref={firstAction} onClick={() => void answer(id(), "keep_mine")}>
              Keep mine
            </Button>
            <Button onClick={() => void answer(id(), "use_disk")}>Use the file on disk</Button>
            <Button onClick={() => void answer(id(), "keep_both")}>Keep both</Button>
          </div>
        </div>
      )}
    </Show>
  );
}
