import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import type { JotraConfig } from "../../types/config";
import type { WindowState } from "../../stores/window/createWindowState";

// The config file's absence is what has the next launch ask its question again
// (ADR-041 section 3), and its answer goes to the file before anything else.
// Run through the boot's own wiring with the real stores.

const h = vi.hoisted(() => ({
  updateConfig: vi.fn<(config: unknown) => Promise<void>>(),
  firstRunState: vi.fn(),
  finishFirstRun: vi.fn(),
  confirmQuitFlush: vi.fn<() => Promise<void>>(),
  moved: null as (() => void) | null,
  position: { x: 0, y: 0 },
  handlers: new Map<string, (payload: unknown) => void>(),
}));

vi.mock("../../services/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../services/tauri")>()),
  updateConfig: h.updateConfig,
  firstRunState: h.firstRunState,
  finishFirstRun: h.finishFirstRun,
  confirmQuitFlush: h.confirmQuitFlush,
  isWindowMinimized: async () => false,
  isWindowFullscreen: async () => false,
  isWindowMaximized: async () => false,
  getLogicalWindowSize: async () => ({ width: 900, height: 620 }),
  getLogicalWindowPosition: async () => h.position,
  onWindowFocusChange: async () => () => {},
  onWindowResized: async () => () => {},
  onWindowCloseRequested: async () => () => {},
  onWindowMoved: async (handler: () => void) => {
    h.moved = handler;
    return () => {};
  },
}));

vi.mock("../../services/events", () => ({
  onEvent: vi.fn(async (kind: string, handler: (payload: unknown) => void) => {
    h.handlers.set(kind, handler);
    return () => {};
  }),
  emitFrontendReady: vi.fn(async () => {}),
}));

const PERSIST_MS = 500;

/** A launch with its window watched, on stores no earlier test has touched. */
async function launch(firstRun: boolean) {
  vi.resetModules();
  h.firstRunState.mockResolvedValue({
    first_run: firstRun,
    hint_dismissed: false,
    file_manager: "Finder",
  });
  const { createBootPlan } = await import("../../stores/window/boot");
  const { firstRunStore } = await import("../../stores/global/first-run");
  const plan = createBootPlan({ editor: {}, tabs: {} } as unknown as WindowState, {
    prepareShell: () => [],
    registerCommands: () => {},
    installKeyboard: () => () => {},
    runMenuAction: () => true,
    afterReveal: [],
  });
  await plan.watchWindow();
  return firstRunStore;
}

async function moveWindow(x: number, y: number): Promise<void> {
  h.position = { x, y };
  h.moved!();
  await vi.advanceTimersByTimeAsync(PERSIST_MS);
}

async function quit(): Promise<void> {
  h.confirmQuitFlush.mockClear();
  h.handlers.get("quit:flush")!({});
  await vi.waitFor(() => expect(h.confirmQuitFlush).toHaveBeenCalledOnce());
}

const written = (): JotraConfig[] => h.updateConfig.mock.calls.map(([config]) => config as JotraConfig);

beforeEach(() => {
  vi.useFakeTimers();
  h.updateConfig.mockReset().mockResolvedValue(undefined);
  h.finishFirstRun.mockReset().mockResolvedValue(null);
  h.confirmQuitFlush.mockReset().mockResolvedValue(undefined);
  h.handlers.clear();
  h.moved = null;
});

afterEach(() => vi.useRealTimers());

describe("the config file under the first launch's question", () => {
  it("is not written by a window moved or closed before the answer", async () => {
    const setup = await launch(true);
    await moveWindow(120, 80);
    expect(h.updateConfig, "before the launch is read").not.toHaveBeenCalled();

    await setup.load();
    expect(setup.step()).toBe("format");
    await moveWindow(140, 90);
    setup.continueFormat();
    await moveWindow(160, 100);
    await quit();
    expect(h.updateConfig).not.toHaveBeenCalled();
  });

  it("keeps the answer when the window moves while it is being written", async () => {
    const setup = await launch(true);
    await setup.load();
    setup.setFormat("md");
    setup.continueFormat();
    setup.toggleApp("graph");
    let land!: (doc: null) => void;
    h.finishFirstRun.mockReturnValue(new Promise<null>((resolve) => (land = resolve)));
    const finishing = setup.continueApps();
    await moveWindow(200, 150);
    expect(h.updateConfig).not.toHaveBeenCalled();

    land(null);
    await finishing;
    await moveWindow(210, 155);
    expect(written()).toHaveLength(1);
    expect(written()[0]!.window).toMatchObject({ x: 210, y: 155 });
    expect(written()[0]!.files.default_extension).toBe("md");
    expect(written()[0]!.apps.graph).toBe(true);
  });

  it("takes the window's place on the way out once the question is answered", async () => {
    const setup = await launch(true);
    await setup.load();
    await moveWindow(300, 200);
    setup.continueFormat();
    await setup.continueApps();
    await quit();
    expect(written()).toHaveLength(1);
    expect(written()[0]!.window).toMatchObject({ x: 300, y: 200 });
  });

  it("is written as ever on a later launch, a setup opened again included", async () => {
    const setup = await launch(false);
    await setup.load();
    await moveWindow(30, 40);
    expect(written()).toHaveLength(1);
    setup.showSetup();
    await moveWindow(50, 60);
    expect(written()).toHaveLength(2);
  });
});
