import * as api from "../../services/tauri";
import { flushAutosave } from "../../services/autosave";
import type { FileHit, SearchResults } from "../../types/search";

/**
 * How long a text search waits on pending saves. A save to a share that
 * stopped answering never settles, and a search that waits on it never shows.
 */
export const SEARCH_FLUSH_DEADLINE_MS = 1000;

async function flushWithin(ms: number): Promise<void> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const deadline = new Promise<void>((resolve) => {
    timer = setTimeout(resolve, ms);
  });
  try {
    await Promise.race([flushAutosave().then(() => undefined, () => undefined), deadline]);
  } finally {
    clearTimeout(timer);
  }
}

/** The searches the palettes and the sidebar run as the person types. */
export const paletteSearch = {
  notesByName(query: string): Promise<FileHit[]> {
    return api.searchNotesByName(query);
  },
  /**
   * The one way into the notes text index (F25). Pending saves are written
   * first, and the backend reindexes every note whose deferred reindex has not
   * run yet before it answers, so text typed a moment ago is found. A failed
   * flush, or one still out at the deadline, still searches: what is on disk
   * is the best answer there is.
   */
  async text(query: string): Promise<SearchResults> {
    await flushWithin(SEARCH_FLUSH_DEADLINE_MS);
    return api.searchBuffers(query);
  },
};
