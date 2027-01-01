import { createSignal, createRoot } from "solid-js";
import type { EditorView } from "@codemirror/view";
import type { Text } from "@codemirror/state";
import { undo } from "@codemirror/commands";
import { checkSpelling, spellingAddIgnoredWord } from "../../services/tauri";
import { configStore } from "./config";
import { dismissToast, showToast } from "./notifications";
import type { SpellingLint } from "../../types/spelling";
import {
  setSpellingLintsIn,
  clearSpellingLints,
  removeSpellingWord,
  spellingEntries,
  checkRanges,
  computeFixChanges,
  computeChosenFix,
  applySpellingFixes,
  type CheckedRange,
  type SpellingEntry,
} from "../../editor/spelling";

// Singleton state — Jotra is single-window. Each pane's editor is checked on
// its own, and the chip, the anchored menu and the preview overlay act on one
// of them: the focused pane's (ADR-056). The store owns each view's debounced
// re-lint, with a generation counter that drops stale results. A re-lint sends what was edited
// since the last one, each stretch widened to its paragraph; edits that leave
// more stretches than one check sends (a Replace All) go as one stretch from
// the first to the last.

const DEBOUNCE_MS = 400;

/** One view's checking: the re-lint it waits for and the newest request. */
interface Checker {
  timer: ReturnType<typeof setTimeout> | null;
  generation: number;
}

function createSpellingStore() {
  // Count of live decorations, published by the editor extension so it never
  // lags the visible underlines.
  const [count, setCount] = createSignal(0);
  // The view the chip, the menu and the fixes act on.
  let view: EditorView | null = null;
  const checkers = new Map<EditorView, Checker>();
  let undoOffer: { view: EditorView; doc: Text; toast: number } | null = null;

  function checkerFor(target: EditorView): Checker {
    let checker = checkers.get(target);
    if (!checker) {
      checker = { timer: null, generation: 0 };
      checkers.set(target, checker);
    }
    return checker;
  }

  /** Drops the re-lint a view waits for and the result it has in flight. */
  function cancel(checker: Checker) {
    if (checker.timer) clearTimeout(checker.timer);
    checker.timer = null;
    checker.generation += 1;
  }

  /** Makes `next` the view the chip, the menu and the fixes act on. */
  function attach(next: EditorView) {
    if (view !== next) withdrawUndo();
    view = next;
    checkerFor(next);
    setCount(spellingEntries(next.state).length);
  }

  /** Leaves the chip, the menu and the fixes with no view. Other panes stay checked. */
  function release() {
    view = null;
    withdrawUndo();
    setCount(0);
  }

  /**
   * Stops checking `target`: spell check off for its note, another note coming
   * into it, or its editor going.
   */
  function detach(target: EditorView | null = view) {
    if (!target) return;
    const checker = checkers.get(target);
    if (checker) cancel(checker);
    checkers.delete(target);
    if (target === view) release();
  }

  /** Called by the editor extension whenever the decoration set changes. */
  function publishCount(next: number) {
    setCount(next);
  }

  /**
   * Schedules a re-lint of what changed in `target` since the last one,
   * dropping any result an intervening edit supersedes. The stretches are read
   * from the view when the debounce fires.
   */
  function requestCheck(target: EditorView | null = view) {
    withdrawStaleUndo();
    if (!target) return;
    const checker = checkerFor(target);
    cancel(checker);
    const requested = checker.generation;
    checker.timer = setTimeout(() => {
      checker.timer = null;
      void checkPending(target, checker, requested);
    }, DEBOUNCE_MS);
  }

  async function checkPending(target: EditorView, checker: Checker, requested: number) {
    const state = target.state;
    const ranges = checkRanges(state);
    if (ranges.length === 0) return;
    let checked: CheckedRange[];
    try {
      checked = await Promise.all(
        ranges.map(async (range): Promise<CheckedRange> => {
          const text = state.doc.sliceString(range.from, range.to);
          const lints = text.length === 0 ? [] : await checkSpelling(text);
          return { ...range, lints: lints.map((lint) => offsetLint(lint, range.from)) };
        }),
      );
    } catch {
      // Leave the prior decorations in place on failure.
      return;
    }
    // A later edit has its own request coming, and the stretches this one
    // sent stay pending for it. A detached view was cancelled.
    if (requested !== checker.generation || target.state.doc !== state.doc) return;
    target.dispatch({ effects: setSpellingLintsIn.of(checked) });
  }

  function offsetLint(lint: SpellingLint, by: number): SpellingLint {
    return { ...lint, fromUtf16: lint.fromUtf16 + by, toUtf16: lint.toUtf16 + by };
  }

  /** Drops all decorations without a re-lint (used when turning the feature off). */
  function clear() {
    if (view) {
      cancel(checkerFor(view));
      view.dispatch({ effects: clearSpellingLints.of() });
    }
    setCount(0);
  }

  /** Current, remapped entries — the source of truth for menus and fixes. */
  function entries(): SpellingEntry[] {
    return view ? spellingEntries(view.state) : [];
  }

  function docSlice(from: number, to: number): string {
    return view ? view.state.doc.sliceString(from, to) : "";
  }

  /** Applies every confident, still-matching fix in one undo step. */
  function fixAll(): number {
    const active = view;
    if (!active) return 0;
    const fixes = computeFixChanges(entries(), docSlice);
    const applied = applySpellingFixes(active, fixes);
    active.focus();
    return applied;
  }

  /**
   * Replaces one flagged word with a suggestion the user picked.
   *
   * The missing single-word action: until now a user could fix everything at
   * once or ignore a word, but not accept one correction. Returns false when
   * the text moved on and the entry no longer matches.
   */
  function applyOne(entry: SpellingEntry, replacement: string): boolean {
    const active = view;
    if (!active) return false;
    const fix = computeChosenFix(entry, docSlice, replacement);
    if (!fix) return false;
    applySpellingFixes(active, [fix]);
    active.focus();
    return true;
  }

  /**
   * Applies only the fixes for the given entries, in one undo step, and says
   * how many words changed. The toast's Undo stays while the file is the one
   * the fix produced.
   */
  function applyEntries(selected: SpellingEntry[]): number {
    const active = view;
    if (!active) return 0;
    const wanted = new Set(selected.map(entryKey));
    const fixes = computeFixChanges(entries(), docSlice, (entry) => wanted.has(entryKey(entry)));
    const fixed = applySpellingFixes(active, fixes);
    if (fixed > 0) offerUndo(active, fixed);
    return fixed;
  }

  function offerUndo(active: EditorView, fixed: number) {
    withdrawUndo();
    const doc = active.state.doc;
    const toast = showToast({
      text: `Fixed ${fixed} word${fixed === 1 ? "" : "s"}`,
      type: "info",
      action: {
        label: "Undo",
        run: () => {
          if (active.state.doc !== doc) return;
          undo(active);
          active.focus();
        },
      },
      onClose: () => {
        if (undoOffer?.toast === toast) undoOffer = null;
      },
    });
    undoOffer = { view: active, doc, toast };
  }

  function withdrawUndo() {
    const offer = undoOffer;
    undoOffer = null;
    if (offer) dismissToast(offer.toast);
  }

  /** Withdraws the Undo once the file is no longer the one the fix produced. */
  function withdrawStaleUndo() {
    if (undoOffer && undoOffer.view.state.doc !== undoOffer.doc) withdrawUndo();
  }

  /** Moves the cursor to an entry and scrolls it into view. */
  function reveal(entry: SpellingEntry) {
    const active = view;
    if (!active) return;
    const docLen = active.state.doc.length;
    const anchor = Math.min(Math.max(entry.from, 0), docLen);
    active.dispatch({ selection: { anchor }, scrollIntoView: true });
    active.focus();
  }

  /** Adds a word to the ignore list and drops its decorations immediately. */
  async function ignoreWord(word: string) {
    for (const checked of checkers.keys()) {
      checked.dispatch({ effects: removeSpellingWord.of(word) });
    }
    await spellingAddIgnoredWord(word);
    // The command persisted the word server-side; resync so a later
    // update_config write does not clobber it with the stale in-memory list.
    await configStore.load();
  }

  return {
    count,
    attach,
    release,
    detach,
    publishCount,
    requestCheck,
    clear,
    entries,
    fixAll,
    applyOne,
    applyEntries,
    reveal,
    ignoreWord,
  };
}

/** Stable identity for an entry across a selection set. */
export function entryKey(entry: SpellingEntry): string {
  return `${entry.from}:${entry.to}:${entry.word}`;
}

export type SpellingStore = ReturnType<typeof createSpellingStore>;
export const spellingStore = createRoot(createSpellingStore);
