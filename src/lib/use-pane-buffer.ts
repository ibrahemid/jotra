import { createMemo, type Accessor } from "solid-js";
import { bufferRegistry } from "../stores/global/buffer-registry";
import { useWindow } from "../components/WindowProvider/WindowProvider";
import { otherPane, type PaneId } from "./pane-layout";
import type { BufferDocument } from "../types/buffer";

/**
 * The tab in front in each pane. The focused pane's is the one the caller is
 * given; the other one is looked up. Both name the same row, so focus moving
 * reloads nothing.
 */
export function createPaneBuffers(
  focusedBuffer: Accessor<BufferDocument | null>,
): (pane: PaneId) => BufferDocument | null {
  const win = useWindow();
  const otherBuffer = createMemo(() => {
    const id = win.panes.activeIn(otherPane(win.panes.focused()));
    if (id === null) return null;
    return bufferRegistry.activeTabs().find((b) => b.id === id) ?? null;
  });
  return (pane) => (win.panes.focused() === pane ? focusedBuffer() : otherBuffer());
}
