// Singleton state — Jotra is single-window.
import { createSignal } from "solid-js";
import * as tauri from "../../services/tauri";
import type {
  ContentHit,
  FileHit,
  GrepOutcome,
  IndexStatus,
  SearchLane,
} from "../../types/search";

const EMPTY_STATUS: IndexStatus = {
  file_count: 0,
  truncated: false,
  has_workspace: false,
};

const [indexStatus, setIndexStatus] = createSignal<IndexStatus>(EMPTY_STATUS);
// The palette's last outcome; the sidebar keeps its own from its batches.
const [lastOutcome, setLastOutcome] = createSignal<GrepOutcome | null>(null);

// Highest generation seen from the backend, per lane. Rust bumps the lane's
// counter per call and cancels that lane's older walk, but batches already in
// flight still arrive; anything stamped below the highest generation belongs to
// a superseded query.
const highestGeneration: Record<SearchLane, number> = { palette: 0, sidebar: 0 };

async function refreshIndexStatus(): Promise<IndexStatus> {
  try {
    const status = await tauri.workspaceIndexStatus();
    setIndexStatus(status);
    return status;
  } catch {
    // No status means no workspace rows: the palette's notice line already
    // tells the user there is nothing indexed to search.
    setIndexStatus(EMPTY_STATUS);
    return EMPTY_STATUS;
  }
}

// A failed search rejects rather than resolving empty: "no matches" and "the
// search never ran" are different answers, and the palette reports the second.
async function searchFiles(query: string): Promise<FileHit[]> {
  if (!query) return [];
  return await tauri.searchWorkspaceFiles(query);
}

export interface ContentBatch {
  hits: ContentHit[];
  outcome: GrepOutcome | null;
}

async function streamContent(
  query: string,
  onBatch: (batch: ContentBatch) => void,
  signal: AbortSignal,
  lane: SearchLane,
): Promise<void> {
  if (!query || !indexStatus().has_workspace) return;
  const isPalette = lane === "palette";
  if (isPalette) setLastOutcome(null);
  try {
    await tauri.searchWorkspaceContent(
      query,
      (batch) => {
        if (signal.aborted) return;
        if (batch.generation < highestGeneration[lane]) return;
        highestGeneration[lane] = batch.generation;
        if (batch.outcome && isPalette) setLastOutcome(batch.outcome);
        onBatch({ hits: batch.hits, outcome: batch.outcome });
      },
      lane,
    );
  } catch (error) {
    // An abort is this store cancelling a superseded query, not a failure.
    if (signal.aborted) return;
    throw error;
  }
}

function reset(): void {
  highestGeneration.palette = 0;
  highestGeneration.sidebar = 0;
  setIndexStatus(EMPTY_STATUS);
  setLastOutcome(null);
}

export const workspaceSearchStore = {
  indexStatus,
  lastOutcome,
  refreshIndexStatus,
  searchFiles,
  streamContent,
  reset,
};
