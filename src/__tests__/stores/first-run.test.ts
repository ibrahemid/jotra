import { describe, it, expect, vi, beforeEach } from "vitest";
import { createRoot } from "solid-js";
import type { BufferDocument } from "../../types/buffer";

const mocks = vi.hoisted(() => ({
  firstRunState: vi.fn(),
  finishFirstRun: vi.fn(),
  dismissFirstRunHint: vi.fn(),
  autoRetitleNote: vi.fn(),
}));

vi.mock("../../services/tauri", () => ({
  firstRunState: mocks.firstRunState,
  finishFirstRun: mocks.finishFirstRun,
  dismissFirstRunHint: mocks.dismissFirstRunHint,
  autoRetitleNote: mocks.autoRetitleNote,
  listActiveBuffers: vi.fn().mockResolvedValue([]),
  listHistory: vi.fn().mockResolvedValue([]),
  renameNote: vi.fn(),
  renameNoteWithLinks: vi.fn(),
  getBuffer: vi.fn(),
  saveBufferContent: vi.fn().mockResolvedValue(undefined),
  previewClose: vi.fn().mockResolvedValue(undefined),
  getConfig: vi.fn(),
  updateConfig: vi.fn().mockResolvedValue(undefined),
}));

import { createFirstRunStore } from "../../stores/global/first-run";
import { openBootTab } from "../../stores/window/boot-tab";
import { bufferRegistry } from "../../stores/global/buffer-registry";
import { configStore } from "../../stores/global/config";

const DOC = {
  id: "note-first",
  title: "Untitled.md",
  filename: "Untitled.md",
  status: "active",
  source_path: "/notes/Untitled.md",
} as unknown as BufferDocument;

function store() {
  return createRoot(createFirstRunStore);
}

describe("what the first launch asks", () => {
  beforeEach(() => {
    mocks.firstRunState.mockReset().mockResolvedValue({
      first_run: true,
      hint_dismissed: false,
      file_manager: "Finder",
    });
    mocks.finishFirstRun.mockReset().mockResolvedValue(null);
  });

  it("asks about the format on a first launch and about nothing on any other", async () => {
    const first = store();
    await first.load();
    expect(first.step()).toBe("format");
    expect(first.format()).toBe("txt");

    mocks.firstRunState.mockResolvedValue({
      first_run: false,
      hint_dismissed: false,
      file_manager: "Finder",
    });
    const later = store();
    await later.load();
    expect(later.step()).toBeNull();
  });

  it("writes nothing until Continue, and then writes the answer that is on screen", async () => {
    const first = store();
    await first.load();
    first.setFormat("md");
    first.continueFormat();
    expect(first.step()).toBe("apps");
    expect(mocks.finishFirstRun).not.toHaveBeenCalled();

    mocks.finishFirstRun.mockResolvedValue(DOC);
    await first.continueApps();

    expect(mocks.finishFirstRun).toHaveBeenCalledWith("md", []);
    expect(configStore.config().files.default_extension).toBe("md");
    expect(bufferRegistry.activeTabs().map((b) => b.id)).toContain(DOC.id);
    expect(first.step()).toBeNull();
  });

  // A launch with tabs to restore opens no new note; the screen still leaves.
  it("leaves the screen when there is no note to open", async () => {
    const first = store();
    await first.load();
    mocks.finishFirstRun.mockResolvedValue(null);

    first.continueFormat();
    await first.continueApps();

    expect(first.step()).toBeNull();
    expect(bufferRegistry.activeTabs().map((b) => b.id)).not.toContain("note-none");
  });

  it("keeps the question up when the answer could not be recorded", async () => {
    const first = store();
    await first.load();
    first.setFormat("md");
    first.continueFormat();
    first.toggleApp("graph");
    mocks.finishFirstRun.mockRejectedValue(new Error("no IPC"));

    await first.continueApps();

    expect(first.step()).toBe("apps");
    expect(first.format()).toBe("md");
    expect(first.isAppChosen("graph")).toBe(true);
    expect(first.failure()).toBe("Could not finish the setup. Press Continue to try again.");
  });

  it("names why the settings could not be written", async () => {
    const said = async (error: unknown) => {
      const first = store();
      await first.load();
      first.continueFormat();
      mocks.finishFirstRun.mockRejectedValueOnce(error);
      await first.continueApps();
      return first.failure();
    };

    expect(await said("ERR_PERMISSION_DENIED: io error: Permission denied (os error 13)")).toBe(
      "Could not finish the setup. Jotra cannot write to its settings folder. Press Continue to try again.",
    );
    expect(await said("ERR_DISK_FULL: io error: No space left on device (os error 28)")).toBe(
      "Could not finish the setup. The disk is full. Press Continue to try again.",
    );
    expect(await said("ERR_WRITE_FAILED: io error: Is a directory (os error 21)")).toBe(
      "Could not finish the setup. Press Continue to try again.",
    );
  });

  // The settings are saved before the first file is made, so a file that could
  // not be made says so about Jotra's own folder.
  it("names Jotra's folder when the first file could not be made", async () => {
    const said = async (error: unknown) => {
      const first = store();
      await first.load();
      first.continueFormat();
      mocks.finishFirstRun.mockRejectedValueOnce(error);
      await first.continueApps();
      return first.failure();
    };
    const folder =
      "Could not finish the setup. Jotra cannot write to its folder. Press Continue to try again.";

    for (const code of ["ERR_PERMISSION_DENIED", "ERR_FOLDER_NOT_WRITABLE", "ERR_READ_ONLY_DESTINATION"]) {
      expect(await said(`ERR_FIRST_FILE: ${code}: the folder is not writable`), code).toBe(folder);
    }
    expect(await said(new Error("ERR_FIRST_FILE: ERR_FOLDER_NOT_WRITABLE"))).toBe(folder);
    expect(await said("ERR_FIRST_FILE: ERR_DISK_FULL: No space left on device (os error 28)")).toBe(
      "Could not finish the setup. The disk is full. Press Continue to try again.",
    );
    expect(await said("ERR_FIRST_FILE: ERR_WRITE_TIMED_OUT: no answer in 10s")).toBe(
      "Could not finish the setup. The disk stopped responding. Press Continue to try again.",
    );
    expect(await said("ERR_FIRST_FILE: There is already a file called Untitled.md.")).toBe(
      "Could not finish the setup. There is already a file called Untitled.md. Press Continue to try again.",
    );
    expect(await said("ERR_FIRST_FILE: database error: locked")).toBe(
      "Could not finish the setup. Press Continue to try again.",
    );
  });

  it("clears the failure line once a later Continue lands", async () => {
    const first = store();
    await first.load();
    first.continueFormat();
    mocks.finishFirstRun.mockRejectedValueOnce("io error: Permission denied (os error 13)");

    await first.continueApps();
    expect(first.failure()).toBe("Could not finish the setup. Press Continue to try again.");

    mocks.finishFirstRun.mockResolvedValueOnce(DOC);
    await first.continueApps();

    expect(first.failure()).toBeNull();
    expect(first.step()).toBeNull();
  });
});

// The config file's absence is what has the next launch ask again, so a person
// who quits on the setup screen must leave none behind.
describe("the config file while the first launch asks", () => {
  beforeEach(() => {
    mocks.firstRunState.mockReset().mockResolvedValue({
      first_run: true,
      hint_dismissed: false,
      file_manager: "Finder",
    });
    mocks.finishFirstRun.mockReset().mockResolvedValue(null);
    mocks.dismissFirstRunHint.mockReset().mockResolvedValue(undefined);
    mocks.autoRetitleNote.mockReset().mockResolvedValue({ kind: "skipped" });
  });

  it("takes no key pressed on the setup screen for the line behind it", async () => {
    const first = store();
    await first.load();

    first.dismissHint();
    first.continueFormat();
    first.dismissHint();
    expect(first.showHint()).toBe(true);
    expect(mocks.dismissFirstRunHint).not.toHaveBeenCalled();
    expect(configStore.config().first_run.hint_dismissed).toBe(false);

    await first.continueApps();
    first.dismissHint();
    expect(first.showHint()).toBe(false);
    expect(mocks.dismissFirstRunHint).toHaveBeenCalledTimes(1);
    expect(configStore.config().first_run.hint_dismissed).toBe(true);
  });

  // Text can come without a key the app sees: pasted with the mouse, dictated.
  it("takes the line away with the first save when no key did", async () => {
    vi.resetModules();
    const { firstRunStore, watchSavesForRetitle } = await import("../../stores/global/first-run");
    const { saveNow } = await import("../../services/autosave");
    const stop = watchSavesForRetitle();
    await firstRunStore.load();
    firstRunStore.dismissHint();
    firstRunStore.continueFormat();
    await firstRunStore.continueApps();
    expect(firstRunStore.showHint()).toBe(true);

    await saveNow(DOC.id, "typed");
    expect(firstRunStore.showHint()).toBe(false);
    expect(mocks.dismissFirstRunHint).toHaveBeenCalledTimes(1);
    stop();
  });

  it("may not be written before the launch is read, nor until the answer is", async () => {
    const first = store();
    expect(first.isAnswered(), "not read yet").toBe(false);
    await first.load();
    expect(first.isAnswered(), "the format step").toBe(false);
    first.continueFormat();
    expect(first.isAnswered(), "the Apps step").toBe(false);

    let land!: (doc: BufferDocument | null) => void;
    mocks.finishFirstRun.mockReturnValueOnce(
      new Promise<BufferDocument | null>((resolve) => (land = resolve)),
    );
    const finishing = first.continueApps();
    expect(first.isAnswered(), "the answer is on its way").toBe(false);
    land(null);
    await finishing;
    expect(first.isAnswered(), "answered").toBe(true);

    first.showSetup();
    expect(first.step()).toBe("format");
    expect(first.isAnswered(), "a setup opened again").toBe(true);
  });

  it("may be written on a launch that asks nothing", async () => {
    mocks.firstRunState.mockResolvedValue({
      first_run: false,
      hint_dismissed: false,
      file_manager: "Finder",
    });
    const later = store();
    await later.load();
    expect(later.isAnswered()).toBe(true);

    mocks.firstRunState.mockRejectedValue(new Error("no IPC"));
    const unread = store();
    await unread.load();
    expect(unread.step()).toBeNull();
    expect(unread.isAnswered()).toBe(true);
  });
});

describe("the tab the window opens on", () => {
  function tabs(activeTabId: string | null) {
    return {
      activeTabId: vi.fn(() => activeTabId),
      setActiveTabId: vi.fn(),
      createTab: vi.fn().mockResolvedValue(undefined),
    };
  }

  it("restores the last tab the session left", async () => {
    const actions = tabs(null);

    await openBootTab(actions, [{ id: "older" }, { id: "newest" }] as BufferDocument[], null);

    expect(actions.setActiveTabId).toHaveBeenCalledWith("newest");
    expect(actions.createTab).not.toHaveBeenCalled();
  });

  it("creates one when there is nothing to restore", async () => {
    const actions = tabs(null);

    await openBootTab(actions, [], null);

    expect(actions.createTab).toHaveBeenCalledTimes(1);
  });

  // The question is answered on an empty window, and the note the answer
  // carries is the one that opens. A tab minted here would be a second empty
  // note nobody asked for.
  it("mints nothing while the first launch is still asking", async () => {
    const actions = tabs(null);

    await openBootTab(actions, [], "format");

    expect(actions.createTab).not.toHaveBeenCalled();
    expect(actions.setActiveTabId).not.toHaveBeenCalled();
  });

  it("leaves a window that already has a tab alone", async () => {
    const actions = tabs("open");

    await openBootTab(actions, [{ id: "newest" }] as BufferDocument[], null);

    expect(actions.createTab).not.toHaveBeenCalled();
    expect(actions.setActiveTabId).not.toHaveBeenCalled();
  });
});
