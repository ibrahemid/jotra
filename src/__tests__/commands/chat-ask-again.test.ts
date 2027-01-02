import { describe, it, expect, vi, beforeEach } from "vitest";

// Ask again readies a question about a file's current text, so the file has to
// be on the row, and readable now, before the question is written.

const mocks = vi.hoisted(() => ({
  chatAttachedSizes: vi.fn(),
  showToast: vi.fn(),
  show: vi.fn(),
}));

vi.mock("../../services/tauri", () => ({
  chatState: vi.fn(),
  chatAttachedSizes: mocks.chatAttachedSizes,
}));

vi.mock("../../stores/global/notifications", () => ({ showToast: mocks.showToast }));

vi.mock("../../components/SettingsModal/SettingsModal", () => ({
  default: () => null,
  openSettings: vi.fn(),
}));

vi.mock("../../stores/global/window-registry", () => ({
  windowRegistry: { getActive: () => ({ chatPanel: { show: mocks.show } }) },
}));

import { askAgain } from "../../commands/chat";
import { chatStore, type ChatProposal } from "../../stores/global/chat";

const PROPOSAL: ChatProposal = {
  path: "Launch.md",
  summary: "Tighten the opening",
  before_hash: "before",
  new_content: "",
  hunks: [],
  status: "pending",
  stale: true,
};

const QUESTION =
  "Launch.md changed since your last proposal. Propose the change again against its current text.";

const README = "/elsewhere/repo/README.md";
const GONE = "This file is no longer there.";

/** What the sizes call finds: a file's key and size, or why it is refused. */
function disk(files: Record<string, { key: string; bytes: number } | string>) {
  mocks.chatAttachedSizes.mockImplementation(async (paths: string[]) =>
    paths.map((path) => {
      const held = files[path];
      if (typeof held === "string") throw held;
      return { path, ...held };
    }),
  );
}

/** The tab in front brings its file onto the row. */
function frontTab(path: string) {
  return chatStore.followTab({
    id: "t1",
    note: { path, name: path.split("/").pop() ?? path, bytes: 9 },
  });
}

beforeEach(() => {
  mocks.chatAttachedSizes.mockReset();
  disk({ "Launch.md": { key: "Launch.md", bytes: 30 } });
  mocks.showToast.mockReset();
  mocks.show.mockReset();
  chatStore.reset();
  for (const note of chatStore.attachments()) chatStore.detach(note.path);
});

describe("asking again about a file that changed", () => {
  it("attaches the file and writes the question", async () => {
    await askAgain(PROPOSAL);

    expect(chatStore.isAttached("Launch.md")).toBe(true);
    expect(chatStore.draft()).toBe(QUESTION);
    expect(mocks.show).toHaveBeenCalledTimes(1);
    expect(mocks.showToast).not.toHaveBeenCalled();
  });

  it("says why the file cannot be attached, and writes no question about it", async () => {
    disk({ "Launch.md": "Launch.md is too large to attach." });

    await askAgain(PROPOSAL);

    expect(mocks.showToast).toHaveBeenCalledWith("Launch.md is too large to attach.", "error");
    expect(chatStore.attachments()).toEqual([]);
    expect(chatStore.draft()).toBe("");
  });
});

describe("asking again about a file already on the row", () => {
  const OUTSIDE: ChatProposal = { ...PROPOSAL, path: README };

  it("writes the question, and its chip says the size it has now", async () => {
    disk({ [README]: { key: README, bytes: 30 } });
    await frontTab(README);

    disk({ [README]: { key: README, bytes: 55 } });
    await askAgain(OUTSIDE);

    expect(chatStore.draft()).toBe(QUESTION.replace("Launch.md", "README.md"));
    expect(mocks.showToast).not.toHaveBeenCalled();
    expect(chatStore.attachments().map(({ path, bytes }) => ({ path, bytes }))).toEqual([
      { path: README, bytes: 55 },
    ]);
  });

  it("says why when the file can no longer be read, and writes no question", async () => {
    disk({ [README]: { key: README, bytes: 30 } });
    await frontTab(README);

    disk({ [README]: GONE });
    await askAgain(OUTSIDE);

    expect(mocks.showToast).toHaveBeenCalledWith(GONE, "error");
    expect(chatStore.draft()).toBe("");
    expect(mocks.show).not.toHaveBeenCalled();
    expect(chatStore.attachments()[0]).toMatchObject({ state: "unreadable", reason: GONE });
  });

  it("writes the question once a file its chip calls unreadable can be read", async () => {
    disk({ [README]: GONE });
    await frontTab(README);

    disk({ [README]: { key: README, bytes: 30 } });
    await askAgain(OUTSIDE);

    expect(mocks.showToast).not.toHaveBeenCalled();
    expect(chatStore.draft()).not.toBe("");
    expect(chatStore.attachments()[0].state).toBe("ok");
  });

  it("says why for a note the last Ask again attached", async () => {
    await askAgain(PROPOSAL);
    chatStore.setDraft("");

    disk({ "Launch.md": GONE });
    await askAgain(PROPOSAL);

    expect(mocks.showToast).toHaveBeenCalledWith(GONE, "error");
    expect(chatStore.draft()).toBe("");
  });

  it("marks the chip of a note its tab brought under its whole path", async () => {
    disk({ "/notes/Launch.md": { key: "Launch.md", bytes: 30 } });
    await frontTab("/notes/Launch.md");

    disk({ "/notes/Launch.md": GONE, "Launch.md": GONE });
    await askAgain(PROPOSAL);

    expect(mocks.showToast).toHaveBeenCalledWith(GONE, "error");
    expect(chatStore.draft()).toBe("");
    expect(chatStore.attachments()).toHaveLength(1);
    expect(chatStore.attachments()[0].state).toBe("unreadable");
  });
});
