import { describe, it, expect, vi, afterEach } from "vitest";
import { render, fireEvent, cleanup } from "@solidjs/testing-library";
import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { spellingMenu, spellingMenuItems } from "../../editor/spelling-menu";
import ContextMenu, { hideContextMenu, showAnchoredMenu } from "../../components/ContextMenu/ContextMenu";
import { computeChosenFix } from "../../editor/spelling";
import type { SpellingEntry } from "../../editor/spelling";

function entry(overrides: Partial<SpellingEntry> = {}): SpellingEntry {
  return {
    from: 3,
    to: 6,
    word: "teh",
    message: "Possible spelling mistake",
    kind: "spelling",
    suggestions: ["the", "tea"],
    confident: true,
    ...overrides,
  };
}

describe("spelling popover rows", () => {
  it("puts the corrections first so one click fixes the word", () => {
    const items = spellingMenuItems(entry(), {
      apply: vi.fn(),
      addToDictionary: vi.fn(),
    });
    expect(items.map((i) => i.label)).toEqual(["the", "tea", 'Add "teh" to dictionary']);
  });

  it("applies the single correction the user clicked", () => {
    const apply = vi.fn();
    const e = entry();
    const items = spellingMenuItems(e, { apply, addToDictionary: vi.fn() });
    items[1].action();
    expect(apply).toHaveBeenCalledWith(e, "tea");
  });

  it("offers a per-word dictionary action", () => {
    const addToDictionary = vi.fn();
    const items = spellingMenuItems(entry(), { apply: vi.fn(), addToDictionary });
    items[items.length - 1].action();
    expect(addToDictionary).toHaveBeenCalledWith("teh");
  });

  it("still offers the dictionary action when there is nothing to suggest", () => {
    const items = spellingMenuItems(entry({ suggestions: [] }), {
      apply: vi.fn(),
      addToDictionary: vi.fn(),
    });
    expect(items[0].label).toBe("No suggestions");
    expect(items[0].disabled).toBe(true);
    expect(items[1].label).toBe('Add "teh" to dictionary');
  });
});

describe("single-word fix", () => {
  const docSlice = (doc: string) => (from: number, to: number) => doc.slice(from, to);

  it("replaces exactly the flagged range", () => {
    const fix = computeChosenFix(entry(), docSlice("in teh middle"), "the");
    expect(fix).toEqual({ from: 3, to: 6, insert: "the" });
  });

  it("accepts a correction the batch fixer would skip", () => {
    // `computeFixChanges` only ever applies the first suggestion, and only for
    // confident entries. An explicit pick is neither of those.
    const fix = computeChosenFix(entry({ confident: false }), docSlice("in teh middle"), "tea");
    expect(fix).toEqual({ from: 3, to: 6, insert: "tea" });
  });

  it("refuses to write through a stale offset", () => {
    // The word moved or was already edited: applying here would corrupt text.
    expect(computeChosenFix(entry(), docSlice("in cat middle"), "the")).toBeNull();
  });
});

describe("double-clicking a flagged word in the editor", () => {
  const nextFrame = () => new Promise<void>((done) => requestAnimationFrame(() => done()));
  let view: EditorView | undefined;

  afterEach(() => {
    hideContextMenu();
    view?.destroy();
    view = undefined;
    cleanup();
  });

  function editorWithFlaggedWord(apply = vi.fn()) {
    render(() => ContextMenu());
    view = new EditorView({
      state: EditorState.create({
        doc: "in teh middle",
        extensions: [
          spellingMenu({
            showAt: (rect, items, bounds) =>
              showAnchoredMenu(rect, items, undefined, bounds, { keepFocus: true }),
            entries: () => [entry()],
            apply,
            addToDictionary: vi.fn(),
          }),
        ],
      }),
      parent: document.body,
    });
    view.posAtCoords = ((): number | null => 4) as EditorView["posAtCoords"];
    view.coordsAtPos = (() => ({ left: 20, right: 40, top: 30, bottom: 46 })) as EditorView["coordsAtPos"];
    view.focus();
    view.dispatch({ selection: { anchor: 3, head: 6 } });
    view.contentDOM.dispatchEvent(
      new MouseEvent("dblclick", { bubbles: true, cancelable: true, button: 0, detail: 2 }),
    );
    return view;
  }

  it("opens the corrections and leaves the editor focused with the word selected", async () => {
    const editor = editorWithFlaggedWord();
    expect(document.querySelector(".context-menu")).not.toBeNull();
    await nextFrame();
    expect(editor.hasFocus).toBe(true);
    expect(document.activeElement).toBe(editor.contentDOM);
    expect(editor.state.selection.main).toMatchObject({ from: 3, to: 6 });
  });

  it("lets a copy shortcut reach the editor and closes the corrections", async () => {
    const editor = editorWithFlaggedWord();
    await nextFrame();
    expect(fireEvent.keyDown(editor.contentDOM, { key: "c", metaKey: true })).toBe(true);
    expect(document.querySelector(".context-menu")).toBeNull();
    expect(editor.hasFocus).toBe(true);
    expect(editor.state.selection.main).toMatchObject({ from: 3, to: 6 });
  });

  it("applies a clicked correction without taking the focus from the editor", async () => {
    const apply = vi.fn();
    const editor = editorWithFlaggedWord(apply);
    await nextFrame();
    const row = [...document.querySelectorAll<HTMLButtonElement>(".context-menu-item")].find(
      (button) => button.textContent === "the",
    )!;
    expect(fireEvent.mouseDown(row)).toBe(false);
    fireEvent.click(row);
    expect(apply).toHaveBeenCalledWith(entry(), "the");
    expect(document.activeElement).toBe(editor.contentDOM);
  });
});
