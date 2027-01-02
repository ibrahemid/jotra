import { Match, Switch } from "solid-js";
import FileChangedBar from "./FileChangedBar";
import RemovedOnDiskBar from "./RemovedOnDiskBar";
import { useWindow } from "../WindowProvider/WindowProvider";
import type { PaneId } from "../../lib/pane-layout";

/**
 * The bar for what happened to the file behind a pane's note. One file, one
 * state, one bar: a note that was both asked about and deleted would otherwise
 * carry two bars saying different things about one file, and the question's
 * answers read the file the deletion says is gone.
 */
export default function FileStateBar(props: { noteId: string | null; pane: PaneId }) {
  const win = useWindow();
  const fileState = () => (props.noteId === null ? "present" : win.editor.noteFileState(props.noteId));

  return (
    <Switch>
      <Match when={fileState() === "removed"}>
        <RemovedOnDiskBar noteId={props.noteId} pane={props.pane} />
      </Match>
      <Match when={fileState() === "changed"}>
        <FileChangedBar noteId={props.noteId} pane={props.pane} />
      </Match>
    </Switch>
  );
}
