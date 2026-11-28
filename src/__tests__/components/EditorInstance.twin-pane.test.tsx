import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, cleanup } from "@solidjs/testing-library";
import { createSignal, Show } from "solid-js";
import { Text } from "@codemirror/state";
import type { BufferDocument } from "../../types/buffer";
import { THRESHOLD_NORMAL_BYTES } from "../../editor/large-file";
import WindowProvider, { useWindow } from "../../components/WindowProvider/WindowProvider";
import type { WindowState } from "../../stores/window/createWindowState";

// A note shown in the second pane starts from the first pane's document
// (ADR-056), and takes its tier and language from that document without
// turning it into one string.

const bufferContent = new Map<string, string>();

vi.mock("../../services/tauri", () => ({
  readBufferContent: vi.fn(async (id: string) => bufferContent.get(id) ?? ""),
  saveBufferContent: vi.fn(async () => null),
  noteDiskState: vi.fn(async () => ({ state: "no_file" })),
  setBufferViewPosition: vi.fn(async () => {}),
}));

vi.mock("../../services/events", () => ({
  onEvent: vi.fn(async () => () => {}),
  emitFrontendReady: vi.fn(async () => {}),
}));

vi.mock("../../stores/global/buffer-registry", () => ({
  bufferRegistry: {
    readContent: vi.fn(async (id: string) => bufferContent.get(id) ?? ""),
  },
}));

function mockBuffer(id: string, name: string, sizeBytes: number): BufferDocument {
  return {
    id,
    title: name,
    filename: name,
    status: "active",
    language: null,
    source_path: `/files/${name}`,
    cursor_pos: 0,
    scroll_pos: 0,
    tab_order: 0,
    created_at: new Date().toISOString(),
    updated_at: new Date().toISOString(),
    closed_at: null,
    read_only: false,
    size_bytes: sizeBytes,
    line_ending: "lf",
    encoding: "UTF-8",
  };
}

async function flushMicrotasks(n = 30) {
  for (let i = 0; i < n; i++) await Promise.resolve();
}

async function mountLeft(buffer: BufferDocument) {
  const EditorInstance = (await import("../../components/Editor/EditorInstance")).default;
  let win!: WindowState;
  const [showRight, setShowRight] = createSignal(false);
  function Capture() {
    win = useWindow();
    return null;
  }
  render(() => (
    <WindowProvider windowId={9641}>
      <Capture />
      <EditorInstance buffer={buffer} pane="left" />
      <Show when={showRight()}>
        <EditorInstance buffer={buffer} pane="right" />
      </Show>
    </WindowProvider>
  ));
  await flushMicrotasks();
  return { win: () => win, showRight: () => setShowRight(true) };
}

describe("EditorInstance: a note shown in both panes", () => {
  beforeEach(() => {
    bufferContent.clear();
    vi.clearAllMocks();
  });

  afterEach(() => {
    vi.restoreAllMocks();
    cleanup();
  });

  it("opens the second pane on the large tier without building the whole text", async () => {
    const lines = Array.from({ length: 4_000 }, (_, i) => `line ${i} of a large log`);
    bufferContent.set("L", lines.join("\n"));
    const { win, showRight } = await mountLeft(mockBuffer("L", "server.log", THRESHOLD_NORMAL_BYTES + 1));
    const left = win().editor.forPane("left");
    const doc = left.getView()?.state.doc;
    expect(doc?.lines).toBe(lines.length);
    expect(left.largeFileMode()).toEqual({ kind: "LargeFile" });

    const whole = vi.spyOn(Text.prototype, "toString");
    showRight();
    await flushMicrotasks();

    const right = win().editor.forPane("right");
    expect(right.currentBufferId()).toBe("L");
    expect(right.getView()?.state.doc).toBe(doc);
    expect(right.largeFileMode()).toEqual({ kind: "LargeFile" });
    expect(whole).not.toHaveBeenCalled();
  });
});
