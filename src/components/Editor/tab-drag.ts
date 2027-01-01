import { createSignal } from "solid-js";
import type { PaneId } from "../../lib/pane-layout";

// Singleton state — Jotra is single-window. The tab strips a dragged tab can
// land on, by pane, and the drag under way. Each strip is a TabBar of its
// own; this is what lets one see a tab dragged out of the other (ADR-056).

/** A strip a tab can be dropped on. */
export interface TabStrip {
  el: HTMLElement;
  /** The tab a drop at `x` goes in front of, or null for after the last one. */
  tabAfter: (x: number) => string | null;
}

/** Where a drop lands: in front of `before`, or after the pane's last tab. */
export interface TabDrop {
  pane: PaneId;
  before: string | null;
}

const strips = new Map<PaneId, TabStrip>();
const [dragged, setDragged] = createSignal<{ id: string; from: PaneId } | null>(null);
const [drop, setDrop] = createSignal<TabDrop | null>(null, {
  equals: (a, b) => a?.pane === b?.pane && a?.before === b?.before,
});

const [pointerX, setPointerX] = createSignal<number | null>(null);

/** Where the pointer holding the dragged tab is, or null with no drag. */
export const dragX = pointerX;

/** The tab being dragged and the pane it left, or null. */
export const draggedTab = dragged;

/** Where the dragged tab would land now, or null while it is over no strip. */
export const tabDrop = drop;

/** Makes `strip` the strip of `pane`; answers the call that stops it. */
export function registerStrip(pane: PaneId, strip: TabStrip): () => void {
  strips.set(pane, strip);
  return () => {
    if (strips.get(pane) === strip) strips.delete(pane);
  };
}

function dropAt(x: number, y: number): TabDrop | null {
  for (const [pane, strip] of strips) {
    const box = strip.el.getBoundingClientRect();
    if (x >= box.left && x <= box.right && y >= box.top && y <= box.bottom) {
      return { pane, before: strip.tabAfter(x) };
    }
  }
  return null;
}

export function startTabDrag(id: string, from: PaneId): void {
  setDragged({ id, from });
  setDrop(null);
}

export function moveTabDrag(x: number, y: number): void {
  setPointerX(x);
  setDrop(dropAt(x, y));
}

/** Ends the drag; answers where it ended, or null. */
export function endTabDrag(x: number | null, y: number | null): TabDrop | null {
  const target = x === null || y === null ? null : dropAt(x, y);
  setDragged(null);
  setDrop(null);
  setPointerX(null);
  return target;
}
