import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { createRoot } from "solid-js";
import type { ContextPack } from "../../services/tauri";

// The index knows the links and tags of a file as it was last saved, so a pack
// waits for the last saves before it asks which files it is made of.

const h = await vi.hoisted(async () => {
  const { createSignal } = await import("solid-js");
  const [activeTabs, setActiveTabs] = createSignal<Array<{ id: string; source_path: string }>>([]);
  return {
    activeTabs,
    setActiveTabs,
    order: [] as string[],
    saveBufferContent: vi.fn(),
    promptContextPack: vi.fn(),
  };
});

vi.mock("../../services/tauri", () => ({
  saveBufferContent: h.saveBufferContent,
  promptContextPack: h.promptContextPack,
  noteAllTags: vi.fn(async () => []),
  getNotesRoot: vi.fn(async () => "/Users/me/Jotra"),
  readClipboardText: vi.fn(),
  writeClipboardText: vi.fn(),
}));
vi.mock("../../stores/global/buffer-registry", () => ({
  bufferRegistry: { activeTabs: h.activeTabs },
}));
vi.mock("../../stores/global/window-registry", () => ({
  windowRegistry: { getActive: () => ({ tabs: { activeTabId: () => "plan" } }) },
}));
vi.mock("../../stores/global/notifications", () => ({ showToast: vi.fn() }));

import { createContextPackStore } from "../../stores/global/context-pack";
import { debouncedSave, resetAutosave } from "../../services/autosave";

const PLAN = "/Users/me/Jotra/work/Plan.md";
const BUDGET = "/Users/me/Jotra/work/Budget.md";

function pack(paths: string[]): ContextPack {
  return {
    text: paths.join("\n"),
    tokens: 10 * paths.length,
    files: paths.map((path) => ({ path, tokens: 10 })),
    skipped: [],
    omitted: 0,
  };
}

let dispose: () => void;

function store() {
  return createRoot((disposeRoot) => {
    dispose = disposeRoot;
    return createContextPackStore();
  });
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.clearAllMocks();
  h.order.length = 0;
  h.setActiveTabs([
    { id: "plan", source_path: PLAN },
    { id: "budget", source_path: BUDGET },
  ]);
  h.saveBufferContent.mockImplementation(async (id: string) => {
    h.order.push(`save ${id}`);
    return "digest";
  });
  h.promptContextPack.mockImplementation(async () => {
    h.order.push("pack");
    return pack(["work/Plan.md", "work/Budget.md"]);
  });
});

afterEach(() => {
  dispose();
  resetAutosave();
  vi.useRealTimers();
});

describe("a context pack asked for while typing is not saved yet", () => {
  it("is asked for once the typing is saved, which leaves nothing to send beside it", async () => {
    debouncedSave("plan", "See [[Budget]].");
    await store().open();

    expect(h.order).toEqual(["save plan", "pack"]);
    expect(h.promptContextPack).toHaveBeenCalledWith({ kind: "linked", path: PLAN }, []);
  });

  it("takes the text a file refused from its tab", async () => {
    h.saveBufferContent.mockImplementation(async (id: string) => {
      if (id === "budget") throw new Error("ERR_FILE_CHANGED_ON_DISK: changed outside");
      return "digest";
    });
    debouncedSave("plan", "See [[Budget]].");
    debouncedSave("budget", "Twelve thousand.");
    await store().open();

    expect(h.promptContextPack.mock.calls[0][1]).toEqual([
      { path: BUDGET, text: "Twelve thousand." },
    ]);
  });

  it("waits a second for a save that never answers, then takes its text from the tab", async () => {
    h.saveBufferContent.mockImplementation(() => new Promise(() => {}));
    debouncedSave("plan", "See [[Budget]].");
    const opening = store().open();

    await vi.advanceTimersByTimeAsync(999);
    expect(h.promptContextPack).not.toHaveBeenCalled();

    await vi.advanceTimersByTimeAsync(1);
    await opening;
    expect(h.promptContextPack.mock.calls[0][1]).toEqual([{ path: PLAN, text: "See [[Budget]]." }]);
  });

  it("is asked for again under the new name when the first save renames the file", async () => {
    const renamed = "/Users/me/Jotra/work/Launch plan.md";
    h.promptContextPack.mockImplementationOnce(async () => {
      h.setActiveTabs([{ id: "plan", source_path: renamed }]);
      return pack([]);
    });
    debouncedSave("plan", "Launch plan");
    const s = store();
    await s.open();

    await vi.waitFor(() => expect(h.promptContextPack).toHaveBeenCalledTimes(2));
    expect(h.promptContextPack.mock.calls[1][0]).toEqual({ kind: "linked", path: renamed });
    await vi.waitFor(() => expect(s.pack()?.files).toHaveLength(2));
  });
});
