import { describe, it, expect, vi, beforeEach } from "vitest";

// The pane holds absolute source paths; the command that reads sizes off disk
// also names notes by their folder-relative key. The join has to be on the
// string the pane already holds, or every lookup misses and the dialog asking
// to send states whatever size the tab happened to record.

type Handler = (payload: unknown) => void;
type SavedListener = Parameters<typeof onAutosaveSuccess>[0];

const mocks = vi.hoisted(() => ({
  chatAttachedSizes: vi.fn(),
  chatOpen: vi.fn(),
  activeTabs: vi.fn<() => { id: string; source_path: string | null; size_bytes: number }[]>(
    () => [],
  ),
  activeTabId: vi.fn<() => string | null>(() => null),
  notePathsInFolder: vi.fn<(folder: string) => Promise<string[]>>(),
  stateOf: vi.fn<(id: string) => string>(() => "clean"),
  root: vi.fn<() => string | null>(() => "/notes"),
}));

const bus = vi.hoisted(() => ({
  handlers: new Map<string, Handler[]>(),
  saved: [] as SavedListener[],
}));

vi.mock("../../services/tauri", () => ({
  chatState: vi.fn(),
  chatAttachedSizes: mocks.chatAttachedSizes,
  chatList: vi.fn().mockResolvedValue([]),
  chatOpen: mocks.chatOpen,
  chatRenderReply: vi.fn(),
  chatSend: vi.fn(),
  chatStop: vi.fn(),
  chatApplyProposal: vi.fn(),
  chatDiscardProposal: vi.fn(),
}));

vi.mock("../../services/events", () => ({
  onEvent: (kind: string, handler: Handler) => {
    bus.handlers.set(kind, [...(bus.handlers.get(kind) ?? []), handler]);
    return Promise.resolve(() => undefined);
  },
}));

vi.mock("../../services/autosave", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../services/autosave")>()),
  onAutosaveSuccess: (listener: SavedListener) => {
    bus.saved.push(listener);
    return () => undefined;
  },
}));

vi.mock("../../stores/global/buffer-registry", () => ({
  bufferRegistry: { activeTabs: mocks.activeTabs },
}));

vi.mock("../../stores/global/link", () => ({
  linkStore: { notePathsInFolder: mocks.notePathsInFolder },
}));

vi.mock("../../stores/global/window-registry", () => ({
  windowRegistry: { getActive: () => ({ tabs: { activeTabId: mocks.activeTabId } }) },
}));

vi.mock("../../stores/global/save-status", () => ({
  saveStatusStore: { stateOf: mocks.stateOf },
}));

vi.mock("../../stores/global/notes", () => ({
  notesStore: { root: mocks.root, contains: (path: string) => path.startsWith("/notes/") },
}));

import { chatStore } from "../../stores/global/chat";
import type { onAutosaveSuccess } from "../../services/autosave";

const LAUNCH = { path: "/notes/Launch.md", name: "Launch.md", bytes: 8 * 1024 };
const NESTED = { path: "/notes/Ideas/Later.md", name: "Later.md", bytes: 100 };
const BIG = "/notes/Big.md";
const README = "/elsewhere/repo/README.md";

// The sentences are Rust's.
const TOO_LARGE = "Big.md is too large to attach.";
const GONE = "This file is no longer there.";
const TOO_MANY = "Attach at most 20 files to one conversation.";

beforeEach(() => {
  mocks.chatAttachedSizes.mockReset();
  mocks.chatOpen.mockReset();
  mocks.activeTabs.mockReset().mockReturnValue([]);
  mocks.activeTabId.mockReset().mockReturnValue(null);
  mocks.notePathsInFolder.mockReset().mockResolvedValue([]);
  mocks.stateOf.mockReset().mockReturnValue("clean");
  mocks.root.mockReset().mockReturnValue("/notes");
  chatStore.reset();
  for (const note of chatStore.attachments()) chatStore.detach(note.path);
});

/** What the sizes call finds on disk: a file's size, or the words it is
 * refused in. One refused file refuses the whole call, and so do more files
 * than one message carries. */
function disk(files: Record<string, number | string>, most = 20) {
  mocks.chatAttachedSizes.mockImplementation(async (paths: string[]) => {
    if (paths.length > most) throw TOO_MANY;
    return paths.map((path) => {
      const held = files[path];
      if (typeof held === "string") throw held;
      return { path, key: path.replace("/notes/", ""), bytes: held };
    });
  });
}

function paths(): string[] {
  return chatStore.attachments().map((note) => note.path);
}

function tab(id: string, path: string, bytes = 10) {
  return { id, note: { path, name: path.split("/").pop() ?? path, bytes } };
}

/** The tabs the editor has open, by their ids. */
function openTabs(tabs: Record<string, string>) {
  mocks.activeTabs.mockReturnValue(
    Object.entries(tabs).map(([id, path]) => ({ id, source_path: path, size_bytes: 10 })),
  );
}

function emit(kind: string, payload: unknown) {
  for (const handler of bus.handlers.get(kind) ?? []) handler(payload);
}

/** Jotra saved the file a tab holds. */
function saveTab(id: string) {
  for (const listener of bus.saved) listener(id, "h", false, { source: "", generation: 1 });
}

async function flush() {
  await new Promise((resolve) => setTimeout(resolve, 0));
  await new Promise((resolve) => setTimeout(resolve, 0));
}

describe("the sizes the send dialog is given", () => {
  it("takes the size the command read off disk", async () => {
    chatStore.attach(LAUNCH);
    mocks.chatAttachedSizes.mockResolvedValue([
      { path: "/notes/Launch.md", key: "Launch.md", bytes: 16 * 1024 },
    ]);

    const refreshed = await chatStore.attachedOnDisk();
    expect(mocks.chatAttachedSizes).toHaveBeenCalledWith(["/notes/Launch.md"]);
    expect(refreshed).toEqual([
      { ...LAUNCH, bytes: 16 * 1024, key: "Launch.md", state: "ok", dirty: false },
    ]);
  });

  it("takes it for a note in a subfolder too", async () => {
    chatStore.attach(NESTED);
    mocks.chatAttachedSizes.mockResolvedValue([
      { path: "/notes/Ideas/Later.md", key: "Ideas/Later.md", bytes: 999 },
    ]);

    const refreshed = await chatStore.attachedOnDisk();
    expect(refreshed[0].bytes).toBe(999);
  });

  it("states one note once when two of its spellings are attached", async () => {
    chatStore.attach(NESTED);
    chatStore.attach({ path: "Ideas/Later.md", name: "Later.md", bytes: 100 });
    mocks.chatAttachedSizes.mockResolvedValue([
      { path: "/notes/Ideas/Later.md", key: "Ideas/Later.md", bytes: 999 },
      { path: "Ideas/Later.md", key: "Ideas/Later.md", bytes: 999 },
    ]);

    const refreshed = await chatStore.attachedOnDisk();

    expect(refreshed).toEqual([
      { ...NESTED, bytes: 999, key: "Ideas/Later.md", state: "ok", dirty: false },
    ]);
  });

  it("keeps the recorded size for a note the command did not answer about", async () => {
    chatStore.attach(LAUNCH);
    mocks.chatAttachedSizes.mockResolvedValue([]);

    const refreshed = await chatStore.attachedOnDisk();
    expect(refreshed[0].bytes).toBe(8 * 1024);
  });
});

describe("a file the sizes call refuses", () => {
  it("answers a pick with the reason and adds no chip", async () => {
    disk({ [BIG]: TOO_LARGE });

    expect(await chatStore.attachByPath(BIG)).toEqual({ ok: false, reason: TOO_LARGE });
    expect(chatStore.attachments()).toEqual([]);
  });

  it("refuses a pick that takes the set over its limit, in the set's words", async () => {
    disk({ [LAUNCH.path]: 10, [NESTED.path]: 10 }, 1);
    await chatStore.attachByPath(LAUNCH.path);

    expect(await chatStore.attachByPath(NESTED.path)).toEqual({ ok: false, reason: TOO_MANY });
    expect(paths()).toEqual([LAUNCH.path]);
  });

  it("attaches a pick beside a file that can no longer be sent", async () => {
    disk({ [LAUNCH.path]: 10 }, 1);
    await chatStore.attachByPath(LAUNCH.path);
    disk({ [LAUNCH.path]: GONE, [NESTED.path]: 30 }, 1);

    expect(await chatStore.attachByPath(NESTED.path)).toEqual({ ok: true });
    expect(paths()).toEqual([LAUNCH.path, NESTED.path]);
    expect(chatStore.attachments()[1]).toMatchObject({ key: "Ideas/Later.md", bytes: 30 });
  });

  it("refuses nothing for a file already on a full row under its other spelling", async () => {
    disk({ [NESTED.path]: 10, "Ideas/Later.md": 10 }, 1);
    await chatStore.attachByPath(NESTED.path);

    expect(await chatStore.attachByPath("Ideas/Later.md")).toEqual({ ok: true });
    expect(paths()).toEqual([NESTED.path]);
  });

  it("attaches the files that can be sent and answers for the one that cannot", async () => {
    disk({ [LAUNCH.path]: 10, [BIG]: TOO_LARGE });

    const answer = await chatStore.attachAll(
      [{ path: BIG, name: "Big.md", bytes: 0 }, LAUNCH],
      { keepRefused: false },
    );

    expect(answer).toEqual({ ok: false, reason: TOO_LARGE });
    expect(paths()).toEqual([LAUNCH.path]);
  });

  it("says why the open file cannot be added", async () => {
    mocks.activeTabId.mockReturnValue("t1");
    mocks.activeTabs.mockReturnValue([{ id: "t1", source_path: BIG, size_bytes: 3_000_000 }]);
    disk({ [BIG]: TOO_LARGE });

    expect(await chatStore.addOpenNote()).toEqual({
      ok: false,
      reason: "refused",
      path: BIG,
      why: TOO_LARGE,
    });
    expect(chatStore.attachments()).toEqual([]);
  });
});

describe("the files of a turn being edited", () => {
  async function edit(files: { path: string; bytes: number }[]) {
    mocks.chatOpen.mockResolvedValue({
      id: "c1",
      title: "A chat",
      created_at: "",
      updated_at: "",
      provider: "ollama",
      model: "a-model",
      turns: [
        {
          role: "user",
          content: "what do they argue",
          attachments: files.map((file) => ({ ...file, hash: "h" })),
          proposals: [],
        },
      ],
    });
    await chatStore.open("c1");
    await chatStore.beginEdit(0);
  }

  it("stay on the row when one can no longer be sent, and it says why", async () => {
    disk({ "Launch.md": 10, "Big.md": TOO_LARGE });

    await edit([
      { path: "Big.md", bytes: 900 },
      { path: "Launch.md", bytes: 9 },
    ]);

    expect(chatStore.attachments()).toEqual([
      { path: "Big.md", name: "Big.md", bytes: 900, state: "unreadable", reason: TOO_LARGE },
      { path: "Launch.md", name: "Launch.md", bytes: 10, key: "Launch.md" },
    ]);
  });

  it("say at once that they are too many together", async () => {
    disk({ "Launch.md": 10, "Other.md": 10 }, 1);

    await edit([
      { path: "Launch.md", bytes: 9 },
      { path: "Other.md", bytes: 9 },
    ]);

    expect(paths()).toEqual(["Launch.md", "Other.md"]);
    expect(chatStore.attachments().some((note) => note.state === "unreadable")).toBe(false);
    expect(chatStore.attachRefusal()).toBe(TOO_MANY);
  });

  it("lose the mark when the tab that lets one be read opens", async () => {
    disk({ [README]: "README.md is not in your folder." });
    await edit([{ path: README, bytes: 9 }]);
    expect(chatStore.attachments()[0].state).toBe("unreadable");

    disk({ [README]: 12 });
    await chatStore.followTab(tab("t1", README));

    expect(paths()).toEqual([README]);
    expect(chatStore.attachments()[0]).toMatchObject({ state: "ok", bytes: 12 });
    expect(chatStore.attachments()[0].reason).toBeUndefined();
  });
});

describe("a marked file of an edited turn", () => {
  it("is one chip when its folder is picked, and loses a mark that no longer holds", async () => {
    disk({ "Ideas/Later.md": GONE });
    await chatStore.attachAll([{ path: "Ideas/Later.md", name: "Later.md", bytes: 9 }]);

    disk({ "Ideas/Later.md": 12, [NESTED.path]: 12 });
    mocks.notePathsInFolder.mockResolvedValue([NESTED.path]);

    expect(await chatStore.attachFolder("Ideas")).toEqual({ ok: true, notes: 0 });
    expect(paths()).toEqual(["Ideas/Later.md"]);
    expect(chatStore.attachments()[0]).toMatchObject({ state: "ok", bytes: 12 });
  });
});

describe("the chip of the tab in front", () => {
  it("says why its file cannot be sent", async () => {
    disk({ [BIG]: TOO_LARGE, [LAUNCH.path]: 10 });
    await chatStore.attachByPath(LAUNCH.path);

    await chatStore.followTab(tab("t1", BIG, 3_000_000));

    expect(chatStore.attachments()).toEqual([
      { path: LAUNCH.path, name: "Launch.md", bytes: 10, key: "Launch.md" },
      {
        path: BIG,
        name: "Big.md",
        bytes: 3_000_000,
        auto: true,
        state: "unreadable",
        reason: TOO_LARGE,
      },
    ]);
    expect(chatStore.attachRefusal()).toBeNull();
  });

  it("does not stand in the way of a folder when its file cannot be sent", async () => {
    disk({ [BIG]: TOO_LARGE, [NESTED.path]: 30 });
    await chatStore.followTab(tab("t1", BIG, 3_000_000));
    mocks.notePathsInFolder.mockResolvedValue([NESTED.path]);

    expect(await chatStore.attachFolder("Ideas")).toEqual({ ok: true, notes: 1 });
    expect(paths()).toEqual([BIG, NESTED.path]);
  });

  it("still refuses the folder that holds its file", async () => {
    disk({ [BIG]: TOO_LARGE, [NESTED.path]: 30 });
    await chatStore.followTab(tab("t1", BIG, 3_000_000));
    mocks.notePathsInFolder.mockResolvedValue([NESTED.path, BIG]);

    expect(await chatStore.attachFolder("Ideas")).toEqual({ ok: false, reason: TOO_LARGE });
    expect(paths()).toEqual([BIG]);
  });

  it("says why the row is over the limit with it, and not once it is gone", async () => {
    disk({ [LAUNCH.path]: 10, [NESTED.path]: 30 }, 1);
    await chatStore.attachByPath(LAUNCH.path);

    await chatStore.followTab(tab("t1", NESTED.path));

    expect(chatStore.attachments()[1]).toEqual({
      path: NESTED.path,
      name: "Later.md",
      bytes: 30,
      key: "Ideas/Later.md",
      auto: true,
    });
    expect(chatStore.attachRefusal()).toBe(TOO_MANY);

    await chatStore.followTab({ id: "t2", note: null });

    expect(paths()).toEqual([LAUNCH.path]);
    expect(chatStore.attachRefusal()).toBeNull();
  });

  it("leaves what was said of the row when it changes nothing on it", async () => {
    disk({ [LAUNCH.path]: 10, [NESTED.path]: 30 });
    await chatStore.attachByPath(LAUNCH.path);
    await chatStore.attachByPath(NESTED.path);
    disk({ [LAUNCH.path]: 10, [NESTED.path]: 30 }, 1);
    await chatStore.attachedOnDisk();
    expect(chatStore.attachRefusal()).toBe(TOO_MANY);

    await chatStore.followTab({ id: "t1", note: null });
    await chatStore.followTab(tab("t2", LAUNCH.path));

    expect(chatStore.attachRefusal()).toBe(TOO_MANY);
  });

  it("loses its mark when the tab list is rebuilt over a file that can be sent", async () => {
    disk({ [BIG]: TOO_LARGE });
    await chatStore.followTab(tab("t1", BIG, 3_000_000));
    disk({ [BIG]: 40 });

    await chatStore.followTab(tab("t1", BIG, 40));

    expect(chatStore.attachments()).toHaveLength(1);
    expect(chatStore.attachments()[0]).toMatchObject({ auto: true, state: "ok", bytes: 40 });
  });
});

describe("a save Jotra makes", () => {
  beforeEach(async () => {
    await chatStore.openPane();
    openTabs({ t1: BIG, t2: LAUNCH.path });
  });

  it("clears the mark of its file when it leaves one that can be sent", async () => {
    disk({ [BIG]: TOO_LARGE });
    await chatStore.followTab(tab("t1", BIG, 3_000_000));
    disk({ [BIG]: 40 });

    saveTab("t1");
    await flush();

    expect(chatStore.attachments()[0]).toMatchObject({ auto: true, state: "ok", bytes: 40 });
  });

  it("reads nothing in another tab while a file on the row is marked", async () => {
    disk({ [BIG]: TOO_LARGE });
    await chatStore.followTab(tab("t1", BIG, 3_000_000));
    mocks.chatAttachedSizes.mockClear();

    saveTab("t2");
    await flush();

    expect(mocks.chatAttachedSizes).not.toHaveBeenCalled();
  });

  it("reads nothing for a file that can be sent while another is marked", async () => {
    disk({ [BIG]: TOO_LARGE, [LAUNCH.path]: 10 });
    await chatStore.attachByPath(LAUNCH.path);
    await chatStore.followTab(tab("t1", BIG, 3_000_000));
    mocks.chatAttachedSizes.mockClear();

    saveTab("t2");
    await flush();

    expect(mocks.chatAttachedSizes).not.toHaveBeenCalled();
  });

  it("reads nothing while every file can be sent", async () => {
    disk({ [LAUNCH.path]: 10 });
    await chatStore.followTab(tab("t2", LAUNCH.path));
    mocks.chatAttachedSizes.mockClear();

    saveTab("t2");
    await flush();

    expect(mocks.chatAttachedSizes).not.toHaveBeenCalled();
  });

  it("takes back that the message carries the saved version", async () => {
    disk({ [LAUNCH.path]: 10 });
    await chatStore.attachByPath(LAUNCH.path);
    mocks.stateOf.mockReturnValue("dirty");
    await chatStore.refreshAttachedSizes();
    expect(chatStore.attachments()[0].dirty).toBe(true);

    mocks.stateOf.mockReturnValue("clean");
    saveTab("t2");
    await flush();

    expect(chatStore.attachments()[0].dirty).toBe(false);
  });

  it("takes back that the row is refused as a whole when its file made it so", async () => {
    const OVER_TOTAL = "Attached files can hold at most 4 MB between them.";
    disk({ [LAUNCH.path]: 10, [NESTED.path]: 10 });
    await chatStore.attachByPath(LAUNCH.path);
    await chatStore.attachByPath(NESTED.path);
    const sizes = mocks.chatAttachedSizes.getMockImplementation();
    mocks.chatAttachedSizes.mockImplementation(async (asked: string[]) => {
      if (asked.length > 1) throw OVER_TOTAL;
      return sizes?.(asked);
    });
    await chatStore.refreshAttachedSizes();
    expect(chatStore.attachRefusal()).toBe(OVER_TOTAL);

    disk({ [LAUNCH.path]: 5, [NESTED.path]: 10 });
    saveTab("t2");
    await flush();

    expect(chatStore.attachRefusal()).toBeNull();
  });
});

describe("a change Jotra did not make", () => {
  beforeEach(async () => {
    await chatStore.openPane();
    openTabs({ t1: README });
  });

  function changed(path: string, change = "modified", newPath: string | null = null) {
    emit("buffer:external", { bufferId: "t1", path, change, newPath, diskHash: null });
  }

  it("clears the mark of a file outside the notes folder once it can be sent", async () => {
    disk({ [README]: "README.md is too large to attach." });
    await chatStore.followTab(tab("t1", README, 3_000_000));
    expect(chatStore.attachments()[0].state).toBe("unreadable");

    disk({ [README]: 400 });
    changed(README);
    await flush();

    expect(chatStore.attachments()).toHaveLength(1);
    expect(chatStore.attachments()[0]).toMatchObject({ auto: true, state: "ok", bytes: 400 });
    expect(chatStore.attachments()[0].reason).toBeUndefined();
  });

  it("marks a file that was deleted, and clears it once the file is back", async () => {
    openTabs({});
    disk({ [README]: 12 });
    await chatStore.followTab(tab("t1", README));

    disk({ [README]: GONE });
    changed(README, "removed");
    await flush();
    expect(chatStore.attachments()[0]).toMatchObject({ state: "unreadable", reason: GONE });

    disk({ [README]: 12 });
    changed(README);
    await flush();
    expect(chatStore.attachments()[0]).toMatchObject({ state: "ok", bytes: 12 });
  });

  it("clears the mark of a file another was moved onto", async () => {
    disk({ [README]: GONE });
    await chatStore.followTab(tab("t1", README));

    disk({ [README]: 12 });
    emit("buffer:external", {
      bufferId: "t2",
      path: "/elsewhere/repo/README.old.md",
      change: "moved",
      newPath: README,
      diskHash: null,
    });
    await flush();

    expect(chatStore.attachments()[0]).toMatchObject({ state: "ok", bytes: 12 });
  });

  it("finds the file by its tab where the change spells it another way", async () => {
    disk({ [README]: GONE });
    await chatStore.followTab(tab("t1", README));

    disk({ [README]: 12 });
    changed("/private/real/repo/README.md");
    await flush();

    expect(chatStore.attachments()[0].state).toBe("ok");
  });

  it("finds a file under another case, separator or Unicode form", async () => {
    const HELD = "C:\\Repo\\\u00c5rsplan.md";
    disk({ [HELD]: GONE });
    await chatStore.followTab({ id: "t9", note: { path: HELD, name: "\u00c5rsplan.md", bytes: 9 } });

    disk({ [HELD]: 12 });
    emit("notes:changed", { path: "c:/repo/\u00c5rsplan.md".normalize("NFD"), removed: false });
    await flush();

    expect(chatStore.attachments()[0].state).toBe("ok");
  });

  it.each(["/notes", null])(
    "finds a file held by the key its folder gives it, the folder being %s",
    async (root) => {
      mocks.root.mockReturnValue(root);
      disk({ "Ideas/Later.md": 10 });
      await chatStore.attachByPath("Ideas/Later.md");

      disk({ "Ideas/Later.md": 90 });
      emit("notes:changed", { path: NESTED.path, removed: false });
      await flush();

      expect(chatStore.attachments()[0].bytes).toBe(90);
    },
  );

  it("marks the files of a folder that is gone", async () => {
    disk({ [NESTED.path]: 10 });
    await chatStore.attachByPath(NESTED.path);

    disk({ [NESTED.path]: GONE });
    emit("notes:changed", { path: "/notes/Ideas", removed: true });
    await flush();

    expect(chatStore.attachments()[0].state).toBe("unreadable");
  });

  it("is heard when more of the folder changed than was named", async () => {
    disk({ [BIG]: TOO_LARGE });
    await chatStore.attachAll([{ path: BIG, name: "Big.md", bytes: 9 }]);

    disk({ [BIG]: 40 });
    emit("notes:swept", { root: "/notes" });
    await flush();

    expect(chatStore.attachments()[0]).toMatchObject({ state: "ok", bytes: 40 });
  });

  it("reads nothing for a file that is not on the row", async () => {
    disk({ [README]: GONE });
    await chatStore.followTab(tab("t1", README));
    mocks.chatAttachedSizes.mockClear();

    emit("buffer:external", {
      bufferId: "t2",
      path: "/elsewhere/README.md",
      change: "modified",
      newPath: null,
      diskHash: null,
    });
    emit("notes:changed", { path: "/notes/README.md", removed: false });
    emit("notes:swept", { root: "/notes" });
    await flush();

    expect(mocks.chatAttachedSizes).not.toHaveBeenCalled();
  });
});

describe("a file Jotra puts back", () => {
  beforeEach(async () => {
    await chatStore.openPane();
  });

  it("loses its mark", async () => {
    disk({ [BIG]: GONE });
    await chatStore.attachAll([{ path: BIG, name: "Big.md", bytes: 9 }]);

    disk({ [BIG]: 40 });
    emit("notes:indexed", { paths: [LAUNCH.path, BIG] });
    await flush();

    expect(chatStore.attachments()[0]).toMatchObject({ state: "ok", bytes: 40 });
  });

  it("costs no read while its chip has nothing to take back", async () => {
    disk({ [LAUNCH.path]: 10 });
    await chatStore.attachByPath(LAUNCH.path);
    mocks.chatAttachedSizes.mockClear();

    emit("notes:indexed", { paths: [LAUNCH.path] });
    await flush();

    expect(mocks.chatAttachedSizes).not.toHaveBeenCalled();
  });
});

describe("a file picked while its chip is on the row", () => {
  it("is read again, and answers why it can no longer be sent", async () => {
    disk({ [README]: 12 });
    await chatStore.followTab(tab("t1", README));

    disk({ [README]: GONE });

    expect(await chatStore.attachByPath(README)).toEqual({ ok: false, reason: GONE });
    expect(chatStore.attachments()).toHaveLength(1);
    expect(chatStore.attachments()[0]).toMatchObject({
      auto: true,
      state: "unreadable",
      reason: GONE,
    });
  });

  it("loses a mark that no longer holds", async () => {
    disk({ [BIG]: TOO_LARGE });
    await chatStore.followTab(tab("t1", BIG, 3_000_000));

    disk({ [BIG]: 400 });

    expect(await chatStore.attachByPath(BIG)).toEqual({ ok: true });
    expect(chatStore.attachments()).toHaveLength(1);
    expect(chatStore.attachments()[0]).toMatchObject({ state: "ok", bytes: 400 });
    expect(chatStore.attachments()[0].reason).toBeUndefined();
  });

  it("loses it to Add open file too", async () => {
    mocks.activeTabId.mockReturnValue("t1");
    openTabs({ t1: BIG });
    disk({ [BIG]: TOO_LARGE });
    await chatStore.followTab(tab("t1", BIG, 3_000_000));
    expect(await chatStore.addOpenNote()).toMatchObject({ ok: false, reason: "refused" });

    disk({ [BIG]: 400 });

    expect(await chatStore.addOpenNote()).toEqual({ ok: true, path: BIG });
    expect(chatStore.attachments()[0]).toMatchObject({ state: "ok", bytes: 400 });
  });

  it("is the same file under the key its folder gives it", async () => {
    disk({ [NESTED.path]: 10 });
    await chatStore.followTab(tab("t1", NESTED.path));

    disk({ [NESTED.path]: GONE, "Ideas/Later.md": GONE });

    expect(await chatStore.attachByPath("Ideas/Later.md")).toEqual({ ok: false, reason: GONE });
    expect(chatStore.attachments()).toHaveLength(1);
    expect(chatStore.attachments()[0]).toMatchObject({ path: NESTED.path, state: "unreadable" });
  });

  it("is the same file under its whole path, before its folder keyed it", async () => {
    disk({ "Big.md": TOO_LARGE, [BIG]: TOO_LARGE });
    await chatStore.attachAll([{ path: "Big.md", name: "Big.md", bytes: 9 }]);
    expect(chatStore.isAttached(BIG)).toBe(true);
    expect(chatStore.isAttached("/notes/Ideas/Big.md")).toBe(false);

    disk({ "Big.md": 40, [BIG]: 40 });

    expect(await chatStore.attachByPath(BIG)).toEqual({ ok: true });
    expect(paths()).toEqual(["Big.md"]);
    expect(chatStore.attachments()[0]).toMatchObject({ state: "ok", bytes: 40 });
  });

  it("stays when the next tab comes forward", async () => {
    disk({ [LAUNCH.path]: 10, [README]: 12 });
    await chatStore.followTab(tab("t1", LAUNCH.path));

    expect(await chatStore.attachByPath(LAUNCH.path)).toEqual({ ok: true });
    await chatStore.followTab(tab("t2", README));

    expect(paths()).toEqual([LAUNCH.path, README]);
    expect(chatStore.attachments().map((note) => note.auto === true)).toEqual([false, true]);
  });

  it("leaves a file of another case to be attached beside it", async () => {
    disk({ "/notes/Plan.md": 10, "/notes/plan.md": 20 });
    await chatStore.attachByPath("/notes/Plan.md");

    expect(await chatStore.attachByPath("/notes/plan.md")).toEqual({ ok: true });
    expect(paths()).toEqual(["/notes/Plan.md", "/notes/plan.md"]);
  });
});

describe("a folder picked while its files are on the row", () => {
  beforeEach(async () => {
    disk({ [NESTED.path]: 10 });
    mocks.notePathsInFolder.mockResolvedValue([NESTED.path]);
    await chatStore.attachFolder("Ideas");
    disk({ [NESTED.path]: GONE });
    await chatStore.refreshAttachedSizes();
    expect(chatStore.attachments()[0].state).toBe("unreadable");
  });

  it("clears a mark that no longer holds", async () => {
    disk({ [NESTED.path]: 12 });

    expect(await chatStore.attachFolder("Ideas")).toEqual({ ok: true, notes: 0 });
    expect(chatStore.attachments()).toHaveLength(1);
    expect(chatStore.attachments()[0]).toMatchObject({ state: "ok", bytes: 12 });
  });

  it("clears it while it adds a file the folder gained", async () => {
    disk({ [NESTED.path]: 12, [BIG]: 40 });
    mocks.notePathsInFolder.mockResolvedValue([NESTED.path, BIG]);

    expect(await chatStore.attachFolder("Ideas")).toEqual({ ok: true, notes: 1 });
    expect(paths()).toEqual([NESTED.path, BIG]);
    expect(chatStore.attachments().some((note) => note.state === "unreadable")).toBe(false);
  });
});

describe("the sizes read again", () => {
  it("leave the row as it changed while they were read", async () => {
    chatStore.attach(LAUNCH);
    chatStore.attach(NESTED);
    let answer: (rows: unknown[]) => void = () => undefined;
    mocks.chatAttachedSizes.mockReturnValue(new Promise((resolve) => (answer = resolve)));

    const reading = chatStore.refreshAttachedSizes();
    chatStore.detach(LAUNCH.path);
    chatStore.attach({ path: BIG, name: "Big.md", bytes: 5 });
    answer([
      { path: LAUNCH.path, key: "Launch.md", bytes: 1 },
      { path: NESTED.path, key: "Ideas/Later.md", bytes: 2 },
    ]);
    await reading;

    expect(chatStore.attachments().map(({ path, bytes }) => ({ path, bytes }))).toEqual([
      { path: NESTED.path, bytes: 2 },
      { path: BIG, bytes: 5 },
    ]);
  });

  it("end on what the last change left, whichever read answers first", async () => {
    chatStore.attach({ path: BIG, name: "Big.md", bytes: 9 });
    let refuse: () => void = () => undefined;
    mocks.chatAttachedSizes.mockReturnValueOnce(
      new Promise((_, reject) => (refuse = () => reject(TOO_LARGE))),
    );
    disk({ [BIG]: 40 });

    const first = chatStore.refreshAttachedSizes();
    const second = chatStore.refreshAttachedSizes();
    await flush();
    refuse();
    await Promise.all([first, second]);

    expect(chatStore.attachments()[0]).toMatchObject({ state: "ok", bytes: 40 });
  });

  it("find one refused file among twenty without asking about each", async () => {
    const names = Array.from({ length: 20 }, (_, at) => `/notes/n${at}.md`);
    const sizes: Record<string, number | string> = Object.fromEntries(names.map((at) => [at, 10]));
    disk(sizes);
    for (const path of names) await chatStore.attachByPath(path);
    disk({ ...sizes, "/notes/n13.md": GONE });
    mocks.chatAttachedSizes.mockClear();

    await chatStore.refreshAttachedSizes();

    const marked = chatStore.attachments().filter((note) => note.state === "unreadable");
    expect(marked.map((note) => [note.path, note.reason])).toEqual([["/notes/n13.md", GONE]]);
    expect(mocks.chatAttachedSizes.mock.calls.length).toBeLessThanOrEqual(12);
  });

  it("ask about a marked file on its own, so the others are asked about once", async () => {
    disk({ [LAUNCH.path]: 10, [NESTED.path]: 30, [BIG]: TOO_LARGE });
    await chatStore.attachAll([LAUNCH, NESTED, { path: BIG, name: "Big.md", bytes: 9 }]);
    mocks.chatAttachedSizes.mockClear();

    await chatStore.refreshAttachedSizes();

    expect(mocks.chatAttachedSizes.mock.calls).toEqual([[[LAUNCH.path, NESTED.path]], [[BIG]]]);
    expect(chatStore.attachments().map((note) => note.state)).toEqual(["ok", "ok", "unreadable"]);
  });

  it("say that the set is refused once a marked file can join it", async () => {
    disk({ [LAUNCH.path]: 10, [BIG]: TOO_LARGE }, 1);
    await chatStore.attachAll([LAUNCH, { path: BIG, name: "Big.md", bytes: 9 }]);
    expect(chatStore.attachRefusal()).toBeNull();

    disk({ [LAUNCH.path]: 10, [BIG]: 40 }, 1);
    await chatStore.refreshAttachedSizes();

    expect(chatStore.attachments().map((note) => note.state)).toEqual(["ok", "ok"]);
    expect(chatStore.attachRefusal()).toBe(TOO_MANY);
  });
});
