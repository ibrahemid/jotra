// Singleton state — Jotra is single-window.
import { createSignal } from "solid-js";
import * as tauri from "../../services/tauri";
import { dirname, isSameOrInside } from "../../lib/path";
import { createFolderListing } from "./folder-listing";
import type { PickedNewFile } from "../../types/workspace";

const [root, setRoot] = createSignal<string | null>(null);
const listing = createFolderListing((path) => tauri.listWorkspaceDir(path), root);

async function hydrate(): Promise<void> {
  const current = await tauri.getWorkspaceRoot();
  setRoot(current);
}

async function openFolder(): Promise<string | null> {
  const picked = await tauri.pickWorkspaceFolder();
  if (picked !== null) {
    listing.forgetAll();
    setRoot(picked);
  }
  return picked;
}

async function closeFolder(): Promise<void> {
  await tauri.clearWorkspaceRoot();
  listing.forgetAll();
  setRoot(null);
}

function handleChanged(path: string, removed: boolean): void {
  const currentRoot = root();
  if (!currentRoot) return;

  if (removed && listing.asked(path)) listing.forgetUnder(path);

  const parent = path === currentRoot ? currentRoot : dirname(path);
  if (listing.asked(parent)) void listing.loadDir(parent);
}

// More changed in the folder than the watcher listed: every folder the tree
// has asked for is read again, once.
function handleSwept(): void {
  if (!root()) return;
  for (const dirPath of listing.askedPaths()) void listing.loadDir(dirPath);
}

// The deepest folder the tree has listed that holds `path`, `path` itself when
// it is one.
function listedFolderOf(path: string, base: string): string | null {
  if (!isSameOrInside(path, base)) return null;
  let current = path;
  for (;;) {
    if (listing.asked(current)) return current;
    if (current === base) return null;
    const parent = dirname(current);
    if (parent === current || !isSameOrInside(parent, base)) return null;
    current = parent;
  }
}

/**
 * Jotra wrote these notes itself (`notes:indexed`), ahead of the folder
 * watcher's report of them: each listed folder holding one is read again,
 * once. A path naming a listed folder (the notes folder, for a walk or a
 * move) reads it and every listed folder under it again.
 */
function handleIndexed(paths: readonly string[]): void {
  const base = root();
  if (!base) return;
  const folders = new Set<string>();
  for (const path of paths) {
    const folder = listedFolderOf(path, base);
    if (folder === null) continue;
    folders.add(folder);
    if (folder !== path) continue;
    for (const asked of listing.askedPaths()) {
      if (isSameOrInside(asked, folder)) folders.add(asked);
    }
  }
  for (const folder of folders) void listing.loadDir(folder);
}

/** Asks where a new file goes, starting at `folder`, and makes it there. `null` when they cancelled. */
async function newFile(folder: string): Promise<PickedNewFile | null> {
  const made = await tauri.pickNewFile(folder);
  if (made && !made.existed) handleChanged(made.path, false);
  return made;
}

async function revealEntry(path: string): Promise<void> {
  await tauri.showWorkspaceEntryInFileManager(path);
}

export const workspaceStore = {
  root,
  hydrate,
  openFolder,
  closeFolder,
  loadDir: listing.loadDir,
  entriesFor: listing.entriesFor,
  errorFor: listing.errorFor,
  unreadableFor: listing.unreadableFor,
  unreadableNamesFor: listing.unreadableNamesFor,
  isLoading: listing.isLoading,
  newFile,
  revealEntry,
  handleChanged,
  handleSwept,
  handleIndexed,
};
