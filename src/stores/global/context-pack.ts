import { createEffect, createRoot, createSignal, untrack } from "solid-js";
import * as api from "../../services/tauri";
import type { ContextPack, PackSkipReason, PackSource } from "../../services/tauri";
import { collectUnsavedContent, flushWithin } from "../../services/autosave";
import { bufferRegistry } from "./buffer-registry";
import { notesStore } from "./notes";
import { clipboardStore } from "./clipboard";
import { showToast } from "./notifications";
import { windowRegistry } from "./window-registry";
import { dirname, isSameOrInside } from "../../lib/path";
import { logFailure } from "../../lib/log";

/** Which files a pack is made of. */
export type PackKind = "linked" | "folder" | "tag";

export type { ContextPack, PackSkipReason };

/** How long a pack waits on pending saves. */
const FLUSH_DEADLINE_MS = 1000;

/**
 * Several files from the folder as one prompt, with a token count and a
 * preview: the file in front and the files it links to, the files of its
 * folder, or the files carrying a tag.
 *
 * Exported for tests; the app holds the one below.
 */
export function createContextPackStore() {
  const [isOpen, setOpen] = createSignal(false);
  const [kind, setKind] = createSignal<PackKind>("folder");
  // The tab in front when the dialog opened.
  const [front, setFront] = createSignal<string | null>(null);
  // The file in front, when the folder holds it: the only file whose links
  // the index knows.
  const [file, setFile] = createSignal<string | null>(null);
  const [folder, setFolder] = createSignal<string | null>(null);
  const [tags, setTags] = createSignal<string[]>([]);
  const [tag, setTag] = createSignal<string | null>(null);
  const [pack, setPack] = createSignal<ContextPack | null>(null);
  const [busy, setBusy] = createSignal(false);
  const [failed, setFailed] = createSignal(false);
  let generation = 0;

  function sourceFor(chosen: PackKind): PackSource | null {
    switch (chosen) {
      case "linked": {
        const path = file();
        return path ? { kind: "linked", path } : null;
      }
      case "folder": {
        const path = folder();
        return path ? { kind: "folder", path } : null;
      }
      case "tag": {
        const name = tag();
        return name ? { kind: "tag", tag: name } : null;
      }
    }
  }

  /** What the open tabs hold that no save has landed yet. */
  function liveTexts(): { path: string; text: string }[] {
    const pathOf = new Map(bufferRegistry.activeTabs().map((doc) => [doc.id, doc.source_path]));
    return collectUnsavedContent().flatMap(({ id, content }) => {
      const path = pathOf.get(id);
      return path ? [{ path, text: content }] : [];
    });
  }

  async function refresh(): Promise<void> {
    const source = sourceFor(kind());
    const requested = ++generation;
    setFailed(false);
    if (!source) {
      setPack(null);
      setBusy(false);
      return;
    }
    setBusy(true);
    try {
      // The index knows a file's links and tags as they were last saved.
      await flushWithin(FLUSH_DEADLINE_MS);
      const result = await api.promptContextPack(source, liveTexts());
      if (requested === generation) setPack(result);
    } catch {
      if (requested !== generation) return;
      logFailure("the files could not be packed as a prompt");
      setPack(null);
      setFailed(true);
    } finally {
      if (requested === generation) setBusy(false);
    }
  }

  async function loadTags(): Promise<void> {
    try {
      const found = (await api.noteAllTags()).map((entry) => entry.tag);
      setTags(found);
      const chosen = tag();
      if (chosen === null || !found.includes(chosen)) chooseTag(found[0] ?? null);
    } catch {
      logFailure("the folder's tags could not be listed");
      setTags([]);
    }
  }

  /** The path of a tab's file, when the folder holds it. */
  function heldPath(tabId: string | null): string | null {
    const root = notesStore.root();
    const path = bufferRegistry.activeTabs().find((doc) => doc.id === tabId)?.source_path ?? null;
    if (root === null || path === null || path === root) return null;
    return isSameOrInside(path, root) ? path : null;
  }

  // The first save of a new file can rename it, and the index then knows its
  // links under the new name alone.
  createEffect(() => {
    if (!isOpen()) return;
    const path = heldPath(front());
    if (path === null || path === untrack(file)) return;
    untrack(() => {
      setFile(path);
      setFolder(dirname(path));
      void refresh();
    });
  });

  /** Opens the dialog on the file in front: its links when the folder holds
   * it, the whole folder when it does not. */
  async function open(): Promise<void> {
    if (notesStore.root() === null) await notesStore.load();
    const root = notesStore.root();
    if (root === null) {
      showToast("Could not find your folder", "error");
      return;
    }
    const tabId = windowRegistry.getActive()?.tabs.activeTabId() ?? null;
    const path = heldPath(tabId);
    setFront(tabId);
    setFile(path);
    setFolder(path === null ? root : dirname(path));
    setKind(path === null ? "folder" : "linked");
    setPack(null);
    setOpen(true);
    void loadTags();
    await refresh();
    // The index holds a tag typed a moment ago once the files were asked for.
    await loadTags();
  }

  function choose(next: PackKind): void {
    if (next === kind()) return;
    setKind(next);
    void refresh();
  }

  function chooseTag(next: string | null): void {
    setTag(next);
    if (kind() === "tag") void refresh();
  }

  function close(): void {
    generation += 1;
    setOpen(false);
    setPack(null);
    setBusy(false);
    setFailed(false);
  }

  /** Puts the prompt on the clipboard and closes; false when there was none. */
  async function copy(): Promise<boolean> {
    const current = pack();
    if (!current || current.files.length === 0) return false;
    try {
      await clipboardStore.copyText(current.text);
    } catch {
      showToast("Could not copy the files", "error");
      return false;
    }
    const count = current.files.length;
    showToast(`Copied ${count} ${count === 1 ? "file" : "files"} as a prompt`, "success");
    close();
    return true;
  }

  return {
    isOpen,
    kind,
    file,
    folder,
    tags,
    tag,
    pack,
    busy,
    failed,
    open,
    choose,
    chooseTag,
    close,
    copy,
  };
}

// Singleton state — Jotra is single-window: one pack dialog.
export const contextPackStore = createRoot(createContextPackStore);
