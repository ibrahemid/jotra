import { workspaceStore } from "../../stores/global/workspace";
import { workspaceSearchStore } from "../../stores/global/workspace-search";
import { notesStore } from "../../stores/global/notes";
import { paletteSearch } from "../../stores/global/palette-search";
import { basename, joinPath, pathKey } from "../../lib/path";
import { bufferTargets, openTarget, type BufferTarget } from "./open-target";
import type { FileHit } from "../../types/search";
import type {
  PaletteResult,
  PaletteResultSection,
  ResultProvider,
} from "../../components/Palette/types";

export const FILES_DEBOUNCE_MS = 120;

export interface FilesProviderOptions {
  order?: number;
  cap?: number;
}

/** NFC, then lowercased: how the file-name index compares names. */
function foldName(text: string): string {
  return text.normalize("NFC").toLowerCase();
}

function matchesBuffer(title: string, sourcePath: string | null, needle: string): boolean {
  if (foldName(title).includes(needle)) return true;
  return sourcePath !== null && foldName(sourcePath).includes(needle);
}

function bufferRow(target: BufferTarget, section?: PaletteResultSection): PaletteResult {
  return {
    id: `file:buffer:${target.doc.id}`,
    icon: "file-text",
    section,
    label: target.doc.title,
    detail: target.doc.source_path ?? (target.kind === "history" ? "Recent" : "Scratch"),
    execute: () => openTarget({ kind: target.kind, id: target.doc.id }),
  };
}

// Open tabs, history, the notes folder and the workspace file-name index in one
// list, deduped by canonical path. A file that is also an open buffer renders
// once, as the buffer, because that copy carries unsaved state.
export function createFilesProvider(options: FilesProviderOptions = {}): ResultProvider {
  return {
    id: "files",
    section: "Files",
    order: options.order ?? 2,
    cap: options.cap ?? 8,
    // `@` narrows the list to file names, as it does in the command palette.
    modes: ["all", "notes"],
    debounceMs: FILES_DEBOUNCE_MS,
    async query(q: string): Promise<PaletteResult[]> {
      const needle = foldName(q);
      const rootPath = workspaceStore.root();
      const targets = bufferTargets();
      const results: PaletteResult[] = [];
      const shown = new Set<string>();

      for (const target of targets) {
        if (needle && !matchesBuffer(target.doc.title, target.doc.source_path, needle)) continue;
        results.push(bufferRow(target));
        if (target.doc.source_path) shown.add(pathKey(target.doc.source_path));
      }

      if (!needle) return results;

      const openByPath = new Map<string, BufferTarget>();
      for (const target of targets) {
        const path = target.doc.source_path;
        if (path && !openByPath.has(pathKey(path))) openByPath.set(pathKey(path), target);
      }
      const [noteHits, folderHits] = await Promise.all([
        paletteSearch.notesByName(q),
        rootPath ? workspaceSearchStore.searchFiles(q) : Promise.resolve<FileHit[]>([]),
      ]);

      // Rows out of a folder's index sit under the folder's own name, the way
      // the sidebar heads that section: the notes folder first, then the one
      // opened with Open Folder. Open tabs and history keep the generic head
      // above: they are not in either folder, and may not be on disk at all.
      const addHit = (absolute: string, row: PaletteResult): void => {
        const key = pathKey(absolute);
        if (shown.has(key)) return;
        shown.add(key);
        const open = openByPath.get(key);
        results.push(open ? bufferRow(open, row.section) : row);
      };

      const notesSection: PaletteResultSection = {
        kind: "notes",
        label: basename(notesStore.root() ?? "") || "Notes",
      };
      for (const hit of noteHits) {
        addHit(hit.path, {
          id: `file:note:${hit.path}`,
          icon: "file-text",
          section: notesSection,
          label: hit.name,
          detail: hit.path,
          execute: () => openTarget({ kind: "file", path: hit.path }),
        });
      }

      if (!rootPath) return results;
      const folderSection: PaletteResultSection = { kind: "files", label: basename(rootPath) };
      for (const hit of folderHits) {
        const absolute = joinPath(rootPath, hit.path);
        addHit(absolute, {
          id: `file:workspace:${hit.path}`,
          icon: "file-text",
          section: folderSection,
          label: hit.name,
          detail: hit.path,
          execute: () => openTarget({ kind: "file", path: absolute }),
        });
      }

      return results;
    },
  };
}
