import { describe, it, expect, vi, beforeEach } from "vitest";

vi.mock("../../services/tauri", () => ({
  pickWorkspaceFolder: vi.fn(),
  clearWorkspaceRoot: vi.fn().mockResolvedValue(undefined),
  listWorkspaceDir: vi.fn(),
  getWorkspaceRoot: vi.fn(),
  pickNewFile: vi.fn(),
}));

import { workspaceStore } from "../../stores/global/workspace";
import {
  pickWorkspaceFolder,
  clearWorkspaceRoot,
  listWorkspaceDir,
  getWorkspaceRoot,
  pickNewFile,
} from "../../services/tauri";
import type { WorkspaceEntry } from "../../types/workspace";

const mockedPick = vi.mocked(pickWorkspaceFolder);
const mockedClear = vi.mocked(clearWorkspaceRoot);
const mockedList = vi.mocked(listWorkspaceDir);
const mockedGetRoot = vi.mocked(getWorkspaceRoot);

function entry(name: string, dir: string, isDir = false): WorkspaceEntry {
  return { name, path: `${dir}/${name}`, is_dir: isDir, conflict_copy: null };
}

describe("workspaceStore", () => {
  beforeEach(async () => {
    vi.clearAllMocks();
    mockedClear.mockResolvedValue(undefined);
    await workspaceStore.closeFolder();
  });

  it("hydrate restores the persisted root", async () => {
    mockedGetRoot.mockResolvedValue("/ws");
    await workspaceStore.hydrate();
    expect(workspaceStore.root()).toBe("/ws");
  });

  it("hydrate leaves root null when nothing persisted", async () => {
    mockedGetRoot.mockResolvedValue(null);
    await workspaceStore.hydrate();
    expect(workspaceStore.root()).toBeNull();
  });

  it("openFolder sets the root from the picker", async () => {
    mockedPick.mockResolvedValue("/picked");
    const root = await workspaceStore.openFolder();
    expect(root).toBe("/picked");
    expect(workspaceStore.root()).toBe("/picked");
  });

  it("newFile lists the folder that holds the file again, and only when one was made", async () => {
    mockedPick.mockResolvedValue("/w");
    mockedList.mockResolvedValue({ entries: [], unreadable: 0 });
    await workspaceStore.openFolder();
    await workspaceStore.loadDir("/w/src");
    mockedList.mockClear();

    vi.mocked(pickNewFile).mockResolvedValueOnce({ path: "/w/src/old.md", existed: true });
    await workspaceStore.newFile("/w/src");
    vi.mocked(pickNewFile).mockResolvedValueOnce(null);
    expect(await workspaceStore.newFile("/w/src")).toBeNull();
    expect(mockedList).not.toHaveBeenCalled();

    vi.mocked(pickNewFile).mockResolvedValueOnce({ path: "/w/src/new.md", existed: false });
    await workspaceStore.newFile("/w/src");
    expect(mockedList.mock.calls).toEqual([["/w/src"]]);
  });

  it("openFolder keeps existing state when the picker is cancelled", async () => {
    mockedPick.mockResolvedValue(null);
    const root = await workspaceStore.openFolder();
    expect(root).toBeNull();
    expect(workspaceStore.root()).toBeNull();
  });

  it("loadDir caches entries reactively", async () => {
    mockedPick.mockResolvedValue("/ws");
    await workspaceStore.openFolder();

    mockedList.mockResolvedValue({ entries: [entry("src", "/ws", true), entry("a.md", "/ws")], unreadable: 0 });
    await workspaceStore.loadDir("/ws");

    expect(workspaceStore.entriesFor("/ws")).toHaveLength(2);
    expect(mockedList).toHaveBeenCalledWith("/ws");
  });

  it("closeFolder clears root and cached listings", async () => {
    mockedPick.mockResolvedValue("/ws");
    await workspaceStore.openFolder();
    mockedList.mockResolvedValue({ entries: [entry("a.md", "/ws")], unreadable: 0 });
    await workspaceStore.loadDir("/ws");

    await workspaceStore.closeFolder();

    expect(workspaceStore.root()).toBeNull();
    expect(workspaceStore.entriesFor("/ws")).toBeUndefined();
    expect(mockedClear).toHaveBeenCalled();
  });

  it("handleChanged reloads the parent dir when cached", async () => {
    mockedPick.mockResolvedValue("/ws");
    await workspaceStore.openFolder();
    mockedList.mockResolvedValue({ entries: [entry("a.md", "/ws")], unreadable: 0 });
    await workspaceStore.loadDir("/ws");

    mockedList.mockResolvedValue({ entries: [entry("a.md", "/ws"), entry("b.md", "/ws")], unreadable: 0 });
    workspaceStore.handleChanged("/ws/b.md", false);
    await vi.waitFor(() => {
      expect(workspaceStore.entriesFor("/ws")).toHaveLength(2);
    });
  });

  it("handleChanged ignores paths whose parent is not cached", async () => {
    mockedPick.mockResolvedValue("/ws");
    await workspaceStore.openFolder();

    workspaceStore.handleChanged("/ws/deep/dir/file.md", false);
    expect(mockedList).not.toHaveBeenCalled();
  });

  it("handleChanged drops the cached listing of a removed directory", async () => {
    mockedPick.mockResolvedValue("/ws");
    await workspaceStore.openFolder();
    mockedList.mockResolvedValue({ entries: [entry("x.md", "/ws/sub")], unreadable: 0 });
    await workspaceStore.loadDir("/ws/sub");

    workspaceStore.handleChanged("/ws/sub", true);
    expect(workspaceStore.entriesFor("/ws/sub")).toBeUndefined();
  });

  it("handleSwept reads every loaded folder again, once", async () => {
    mockedPick.mockResolvedValue("/ws");
    await workspaceStore.openFolder();
    mockedList.mockResolvedValue({ entries: [entry("a.md", "/ws")], unreadable: 0 });
    await workspaceStore.loadDir("/ws");
    await workspaceStore.loadDir("/ws/sub");
    mockedList.mockClear();

    workspaceStore.handleSwept();

    await vi.waitFor(() => expect(mockedList).toHaveBeenCalledTimes(2));
    expect(mockedList.mock.calls.map(([dir]) => dir).sort()).toEqual(["/ws", "/ws/sub"]);
  });

  it("counts the entries a listing could not read", async () => {
    mockedPick.mockResolvedValue("/ws");
    await workspaceStore.openFolder();
    mockedList.mockResolvedValue({ entries: [entry("a.md", "/ws")], unreadable: 2 });

    await workspaceStore.loadDir("/ws");

    expect(workspaceStore.entriesFor("/ws")).toHaveLength(1);
    expect(workspaceStore.unreadableFor("/ws")).toBe(2);
  });

  it("is loading while a listing runs, and only then (NV-16)", async () => {
    mockedPick.mockResolvedValue("/ws");
    await workspaceStore.openFolder();
    let finish!: () => void;
    mockedList.mockReturnValueOnce(
      new Promise((resolve) => {
        finish = () => resolve({ entries: [], unreadable: 0 });
      }),
    );

    const running = workspaceStore.loadDir("/ws");
    expect(workspaceStore.isLoading("/ws")).toBe(true);
    expect(workspaceStore.entriesFor("/ws")).toBeUndefined();
    finish();
    await running;

    expect(workspaceStore.isLoading("/ws")).toBe(false);
    expect(workspaceStore.entriesFor("/ws")).toEqual([]);
  });

  it("says a folder it could not list could not be read, and keeps what it listed (NV-16)", async () => {
    mockedPick.mockResolvedValue("/ws");
    await workspaceStore.openFolder();
    mockedList.mockRejectedValueOnce(new Error("EACCES"));

    await workspaceStore.loadDir("/ws");

    expect(workspaceStore.entriesFor("/ws")).toBeUndefined();
    expect(workspaceStore.errorFor("/ws")).toBe("Could not read this folder.");

    mockedList.mockResolvedValue({ entries: [entry("a.md", "/ws")], unreadable: 0 });
    await workspaceStore.loadDir("/ws");
    expect(workspaceStore.errorFor("/ws")).toBeNull();

    mockedList.mockRejectedValueOnce(new Error("EACCES"));
    await workspaceStore.loadDir("/ws");
    expect(workspaceStore.entriesFor("/ws")).toHaveLength(1);
    expect(workspaceStore.errorFor("/ws")).toBe("Could not read this folder.");
  });

  it("handleSwept reads nothing with no folder open", () => {
    workspaceStore.handleSwept();
    expect(mockedList).not.toHaveBeenCalled();
  });

  async function openWithListed(...dirs: string[]) {
    mockedPick.mockResolvedValue("/ws");
    await workspaceStore.openFolder();
    mockedList.mockResolvedValue({ entries: [], unreadable: 0 });
    for (const dir of dirs) await workspaceStore.loadDir(dir);
    mockedList.mockClear();
  }

  function listedAgain(): string[] {
    return mockedList.mock.calls.map(([dir]) => dir).sort();
  }

  it("lists a folder again, once, when Jotra writes notes into it", async () => {
    await openWithListed("/ws", "/ws/notes", "/ws/src");
    mockedList.mockResolvedValue({ entries: [entry("new.md", "/ws/notes")], unreadable: 0 });

    workspaceStore.handleIndexed(["/ws/notes/new.md", "/ws/notes/other.md"]);

    await vi.waitFor(() => expect(workspaceStore.entriesFor("/ws/notes")).toHaveLength(1));
    expect(listedAgain()).toEqual(["/ws/notes"]);
  });

  it("lists the nearest listed folder for a note in a folder the tree has not opened", async () => {
    await openWithListed("/ws", "/ws/notes");

    workspaceStore.handleIndexed(["/ws/notes/daily/2026/today.md"]);

    await vi.waitFor(() => expect(listedAgain()).toEqual(["/ws/notes"]));
  });

  it("lists a folder Jotra walked or moved notes in, and the listed folders under it", async () => {
    await openWithListed("/ws", "/ws/notes", "/ws/notes/a", "/ws/src");

    workspaceStore.handleIndexed(["/ws/notes"]);

    await vi.waitFor(() => expect(listedAgain()).toEqual(["/ws/notes", "/ws/notes/a"]));
  });

  it("lists nothing for notes outside the open folder, or with no folder open", async () => {
    workspaceStore.handleIndexed(["/ws/notes/new.md"]);
    expect(mockedList).not.toHaveBeenCalled();

    await openWithListed("/ws");
    workspaceStore.handleIndexed(["/elsewhere/notes/new.md", "/wsx/new.md"]);
    expect(mockedList).not.toHaveBeenCalled();
  });
});
