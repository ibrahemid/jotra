import { describe, it, expect, vi, afterEach } from "vitest";
import { render, cleanup } from "@solidjs/testing-library";
import { EditorSelection } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import type { BufferDocument } from "../../types/buffer";
import WindowProvider from "../../components/WindowProvider/WindowProvider";
import { configStore, EDITOR_FONT_DEFAULT } from "../../stores/global/config";
import { editorZoom } from "../../stores/global/editor-zoom";
import { installGridLayout, type GridLayout } from "../editor/fixtures/grid-layout";

const bufferContent = new Map<string, string>();

vi.mock("../../services/tauri", () => ({
  readBufferContent: vi.fn(async (id: string) => bufferContent.get(id) ?? ""),
  saveBufferContent: vi.fn(async () => {}),
  getConfig: vi.fn(),
  updateConfig: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("../../services/events", () => ({
  onEvent: vi.fn(async () => () => {}),
  emitFrontendReady: vi.fn(async () => {}),
}));

vi.mock("../../stores/global/buffer-registry", () => ({
  bufferRegistry: {
    readContent: vi.fn(async (id: string) => bufferContent.get(id) ?? ""),
  },
}));

function mockBuffer(id: string, name: string): BufferDocument {
  return {
    id,
    title: name,
    filename: name,
    status: "active",
    language: null,
    source_path: `/files/${name}`,
    cursor_pos: 0,
    scroll_pos: 0,
    tab_order: 0,
    created_at: new Date().toISOString(),
    updated_at: new Date().toISOString(),
    closed_at: null,
    read_only: false,
    size_bytes: 0,
    line_ending: "lf",
    encoding: "UTF-8",
  };
}

const LIST = [
  "1. should unpaid pre-orders auto send to the kitchen at their time, or only after payment",
  "2. 20 dec orders angsl (paid) and s (unpaid), were they collected",
  "3. is the upstairs kitchen printer working now",
  "4. change payment method: only while the shift is still open, or after closing too",
  "5. if a customer was overcharged, keep the same invoice number with the new total, or a new number",
  "6. typing the quantity: only in pos, or in the customer qr order too",
  "7. sales report during the shift: manager only, and hide the totals from cashiers and waiters",
  "8. qr on the customer screen: your bank duitnow qr, or online payment",
  "9. which reports do you need, send me the list or a photo from the old pos",
].join("\n");
const LINES = 9;

// Taller than the list at every size below, as a pane is for a short note.
const PANE_HEIGHT = 4000;
// Wide enough that no line wraps at the largest size below.
const WIDE_PANE = 4000;
// Narrow enough that every line wraps once the text is enlarged.
const NARROW_PANE = 480;

// Each entry is a run of zoom steps from the default size; the caret is walked
// after every run.
const ZOOM_RUNS: ReadonlyArray<readonly [string, readonly number[]]> = [
  ["in three steps", [3]],
  ["out five steps", [-5]],
  ["in and back out", [6, -6]],
  ["in, part of the way out, then past the default", [10, -4, -8]],
  ["far in and far out, twice", [18, -20, 14, -9]],
];

let nextWindowId = 9800;

async function mountList(paneWidth: number, name = "list.md") {
  const id = `ZC${nextWindowId}`;
  bufferContent.set(id, LIST);
  const EditorInstance = (await import("../../components/Editor/EditorInstance")).default;
  const { container } = render(() => (
    <WindowProvider windowId={nextWindowId++}>
      <EditorInstance buffer={mockBuffer(id, name)} />
    </WindowProvider>
  ));
  await vi.waitFor(() => expect(container.querySelectorAll(".cm-line").length).toBe(LINES));
  const content = container.querySelector<HTMLElement>(".cm-content");
  const view = content ? EditorView.findFromDOM(content) : null;
  if (!view) throw new Error("the editor view did not mount");
  const layout = installGridLayout({
    fontSize: () => configStore.config().editor.font_size,
    paneWidth,
    paneHeight: PANE_HEIGHT,
  });
  await nextMeasure(view);
  return { view, layout };
}

/** Resolves once the view has run a measure pass, as it does on the next frame. */
async function nextMeasure(view: EditorView): Promise<void> {
  await new Promise<void>((resolve) => view.requestMeasure({ read: () => resolve() }));
}

async function zoomBy(view: EditorView, steps: number): Promise<void> {
  for (let step = 0; step < Math.abs(steps); step++) {
    if (steps > 0) editorZoom.zoomIn();
    else editorZoom.zoomOut();
    await nextMeasure(view);
  }
}

function press(view: EditorView, key: "ArrowDown" | "ArrowUp"): void {
  const keyCode = key === "ArrowDown" ? 40 : 38;
  view.contentDOM.dispatchEvent(new KeyboardEvent("keydown", { key, code: key, keyCode, bubbles: true, cancelable: true }));
}

function click(view: EditorView, x: number, y: number): void {
  const init = { clientX: x, clientY: y, button: 0, detail: 1, bubbles: true, cancelable: true };
  view.contentDOM.dispatchEvent(new MouseEvent("mousedown", init));
  view.contentDOM.ownerDocument.dispatchEvent(new MouseEvent("mouseup", init));
}

const caretLine = (view: EditorView) => view.state.doc.lineAt(view.state.selection.main.head).number;

function caretTop(view: EditorView): number {
  const { head, assoc } = view.state.selection.main;
  const coords = view.coordsAtPos(head, assoc || 1);
  if (!coords) throw new Error(`no coordinates for the caret at ${head}`);
  return coords.top;
}

function walk(view: EditorView, key: "ArrowDown" | "ArrowUp", presses: number): number[] {
  const visited = [caretLine(view)];
  for (let i = 0; i < presses; i++) {
    press(view, key);
    visited.push(caretLine(view));
  }
  return visited;
}

const DOWN = Array.from({ length: LINES }, (_, i) => i + 1);
const UP = DOWN.slice().reverse();

describe("EditorInstance: the caret after a font zoom", () => {
  afterEach(() => {
    configStore.setEditorFontSize(EDITOR_FONT_DEFAULT);
    vi.restoreAllMocks();
    cleanup();
  });

  it.each(ZOOM_RUNS)("Down and Up stop on every line after zooming %s", async (_name, runs) => {
    const { view } = await mountList(WIDE_PANE);
    expect(walk(view, "ArrowDown", LINES - 1)).toEqual(DOWN);
    expect(walk(view, "ArrowUp", LINES - 1)).toEqual(UP);

    for (const steps of runs) {
      await zoomBy(view, steps);
      const size = configStore.config().editor.font_size;
      view.dispatch({ selection: EditorSelection.cursor(0) });
      expect(walk(view, "ArrowDown", LINES - 1), `Down at ${size}px`).toEqual(DOWN);
      expect(walk(view, "ArrowUp", LINES - 1), `Up at ${size}px`).toEqual(UP);
    }
  });

  it("keeps Down and Up on every line of a plain-text file after a zoom", async () => {
    const { view } = await mountList(WIDE_PANE, "list.txt");
    await zoomBy(view, 7);
    await zoomBy(view, -11);
    expect(walk(view, "ArrowDown", LINES - 1)).toEqual(DOWN);
    expect(walk(view, "ArrowUp", LINES - 1)).toEqual(UP);
  });

  it("puts the caret on the clicked line after a zoom", async () => {
    const { view, layout } = await mountList(WIDE_PANE);
    for (const steps of [8, -13, 9]) {
      await zoomBy(view, steps);
      const size = configStore.config().editor.font_size;
      for (let line = LINES; line >= 1; line--) {
        const column = 4;
        click(view, (column + 0.25) * layout.charWidth(), (line - 0.5) * layout.lineHeight());
        const head = view.state.selection.main.head;
        expect(caretLine(view), `line clicked at ${size}px`).toBe(line);
        expect(head - view.state.doc.line(line).from, `column clicked at ${size}px`).toBe(column);
      }
    }
  });

  it("moves one row at a time through wrapped lines after a zoom", async () => {
    const { view, layout } = await mountList(NARROW_PANE);
    for (const steps of [8, -5, 9, -14]) {
      await zoomBy(view, steps);
      const size = configStore.config().editor.font_size;
      const rows = LIST.split("\n").reduce((sum, line) => sum + layout.rowsFor(line.length), 0);
      expect(rows, `the list wraps at ${size}px`).toBeGreaterThan(LINES);

      view.dispatch({ selection: EditorSelection.cursor(0) });
      const first = caretTop(view);
      for (let row = 1; row < rows; row++) {
        press(view, "ArrowDown");
        expect(caretTop(view) - first, `Down to row ${row + 1} at ${size}px`).toBeCloseTo(row * layout.lineHeight(), 3);
      }
      expect(caretLine(view)).toBe(LINES);
      for (let row = rows - 2; row >= 0; row--) {
        press(view, "ArrowUp");
        expect(caretTop(view) - first, `Up to row ${row + 1} at ${size}px`).toBeCloseTo(row * layout.lineHeight(), 3);
      }
      expect(caretLine(view)).toBe(1);

      for (let line = LINES; line >= 1; line--) {
        const top = view.lineBlockAt(view.state.doc.line(line).from).top;
        click(view, layout.charWidth(), top + layout.lineHeight() / 2);
        expect(caretLine(view), `line clicked at ${size}px`).toBe(line);
      }
    }
  });
});
