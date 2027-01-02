import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { createBackend } from "../../../demo/backend/backend";
import { installIpc } from "../../../demo/ipc";
import type { CommandUsage } from "../../types/command-usage";
import type { JotraConfig } from "../../types/config";

// Which command answers Ctrl+Q turns on the order App.tsx registers them in,
// some from effects and some while the window boots, so the whole window is
// mounted here, on the demo's in-memory host.

vi.hoisted(() => {
  Object.defineProperty(navigator, "platform", { value: "Win32", configurable: true });
  // The tab bar calls both as it draws, and jsdom has neither.
  Element.prototype.scrollIntoView = () => {};
  window.matchMedia = ((query: string) => ({
    matches: false,
    media: query,
    addEventListener: () => {},
    removeEventListener: () => {},
  })) as unknown as typeof window.matchMedia;
});

/** Loading every module of the app is slow on a busy machine. */
const LAUNCH_MS = 60_000;
const ANSWER_MS = 5_000;

const CTRL_Q: KeyboardEventInit = { key: "q", code: "KeyQ", ctrlKey: true };
const SHIFT: KeyboardEventInit = { key: "Shift", code: "ShiftLeft", shiftKey: true };

/** What the window finds on disk. */
interface Disk {
  /** The shortcuts in config.toml. */
  keybindings?: Record<string, string>;
  /** The command usage in jotra.db. */
  usage?: Record<string, CommandUsage>;
  /** Whether jotra.db fails to read the open tabs. */
  hasUnreadableTabs?: boolean;
}

interface Launch {
  /** The commands the window sent, in order. */
  sent: string[];
  /** The command usage jotra.db holds. */
  storedUsage: () => Record<string, CommandUsage>;
  /** Asks the window for its last writes, as the exit does, and waits for the answer. */
  flushBeforeQuit: () => Promise<void>;
  /** Ends the window and every module behind it, as the end of the process does. */
  end: () => void;
}

/** Opens the window, with Rewrite and Dictation on. */
async function launch({
  keybindings = {},
  usage = {},
  hasUnreadableTabs = false,
}: Disk): Promise<Launch> {
  const sent: string[] = [];
  let storedUsage: Launch["storedUsage"] = () => ({});
  const bridge = installIpc((ipc) => {
    const { handle } = createBackend(ipc);
    const config = handle("get_config", {}) as JotraConfig;
    handle("update_config", {
      config: {
        ...config,
        keybindings,
        ai: { ...config.ai, rewrite: { ...config.ai.rewrite, enabled: true } },
        dictation: { ...config.dictation, enabled: true },
      },
    });
    handle("record_command_uses", {
      uses: Object.entries(usage).map(([id, use]) => ({ id, ...use })),
    });
    storedUsage = () => handle("get_command_usage", {}) as Record<string, CommandUsage>;
    return (command, args, raw) => {
      sent.push(command);
      if (hasUnreadableTabs && command === "list_active_buffers") return Promise.reject("locked");
      return handle(command, args, raw);
    };
  });

  // Loaded with the app: `end` throws Solid away with every other module.
  const { render } = await import("solid-js/web");
  const { default: App } = await import("../../App");
  const root = document.body.appendChild(document.createElement("div"));
  const dispose = render(App, root);
  // The boot prunes the usage last, and builds the key map once more behind it.
  // Without the tabs it stops short, on the screen that says so.
  await vi.waitFor(() => {
    if (hasUnreadableTabs) {
      expect(root.textContent).toContain("could not open its list of files");
      return;
    }
    expect(root.querySelector(".cm-editor")).not.toBeNull();
    expect(sent).toContain("prune_command_usage");
  }, LAUNCH_MS);
  await new Promise((done) => setTimeout(done));

  return {
    sent,
    storedUsage,
    flushBeforeQuit: async () => {
      bridge.emit("jotra://flush-before-quit", { kind: "quit:flush", payload: {} });
      await vi.waitFor(() => expect(sent).toContain("confirm_quit_flush"), ANSWER_MS);
    },
    end: () => {
      dispose();
      document.body.replaceChildren();
      vi.resetModules();
    },
  };
}

function press(key: KeyboardEventInit): void {
  const target = document.activeElement ?? document.body;
  target.dispatchEvent(new KeyboardEvent("keydown", { ...key, bubbles: true, cancelable: true }));
}

function rowLabels(within: ParentNode): (string | null)[] {
  return [...within.querySelectorAll(".palette-item-label")].map((label) => label.textContent);
}

/** Opens the command palette and answers its search field. */
async function openPalette(): Promise<HTMLInputElement> {
  press(SHIFT);
  press(SHIFT);
  await vi.waitFor(
    () => expect(document.activeElement?.className).toBe("palette-input"),
    ANSWER_MS,
  );
  return document.activeElement as HTMLInputElement;
}

async function chooseInPalette(label: string): Promise<void> {
  const field = await openPalette();
  field.value = label;
  field.dispatchEvent(new InputEvent("input", { bubbles: true }));
  await vi.waitFor(() => expect(rowLabels(document)[0]).toBe(label), ANSWER_MS);
  press({ key: "Enter", code: "Enter" });
}

async function chooseInTitleBarMenu(label: string): Promise<void> {
  document.querySelector<HTMLButtonElement>('[aria-label="Jotra menu"]')!.click();
  const items = [...document.querySelectorAll<HTMLButtonElement>('[role="menuitem"]')];
  items.find((item) => item.querySelector(".context-menu-label")?.textContent === label)!.click();
  await Promise.resolve();
}

describe("Quit Jotra in the whole window", () => {
  let app: Launch;

  const quitRequests = () => app.sent.filter((command) => command === "quit_app").length;

  beforeAll(async () => {
    app = await launch({ keybindings: { "dictation.toggle": "CmdOrCtrl+Q" } });
  }, LAUNCH_MS);

  afterAll(() => app?.end());

  it("leaves Ctrl+Q to the command config.toml gives it to", async () => {
    press(CTRL_Q);
    expect(quitRequests()).toBe(0);
    await vi.waitFor(() => expect(app.sent).toContain("dictation_start"), ANSWER_MS);
  });

  it("leaves Ctrl+Q to any other command it is given to", async () => {
    const { getAllCommands, registerCommand } = await import("../../commands/registry");
    const { isCommandOffered } = await import("../../commands/app-commands");
    const { rebuildKeyMap, setKeybindingOverrides } = await import("../../commands/keybindings");
    const others = getAllCommands().filter((cmd) => cmd.id !== "app.quit" && isCommandOffered(cmd));
    // One from each way a command reaches the registry: an effect of its own,
    // an app switch, and the boot.
    for (const id of ["notes.showFolder", "ai.proofread", "dictation.toggle", "note.new"]) {
      expect(others.map((command) => command.id)).toContain(id);
    }

    const quits: string[] = [];
    for (const command of others) {
      const before = quitRequests();
      registerCommand({ ...command, execute: () => {} });
      setKeybindingOverrides({ [command.id]: "CmdOrCtrl+Q" });
      rebuildKeyMap();
      press(CTRL_Q);
      if (quitRequests() > before) quits.push(command.id);
      registerCommand(command);
    }
    setKeybindingOverrides({});
    rebuildKeyMap();

    expect(quits).toEqual([]);
  });

  it("answers Ctrl+Q when no other command has it", () => {
    const before = quitRequests();
    press(CTRL_Q);
    expect(quitRequests()).toBe(before + 1);
  });

  it(
    "is not under Recent on the next launch, whichever way it was chosen",
    async () => {
      const { executeCommand } = await import("../../commands/registry");
      const { commandUsageStore } = await import("../../stores/global/command-usage");
      await commandUsageStore.clear();
      const before = quitRequests();

      executeCommand("sidebar.toggle");
      press(CTRL_Q);
      await chooseInTitleBarMenu("Quit Jotra");
      expect(quitRequests()).toBe(before + 2);
      expect(Object.keys(commandUsageStore.usage())).toEqual(["sidebar.toggle"]);

      await chooseInPalette("Quit Jotra");
      await vi.waitFor(() => expect(quitRequests()).toBe(before + 3), ANSWER_MS);
      await app.flushBeforeQuit();
      const usage = app.storedUsage();
      app.end();

      app = await launch({ usage });
      await openPalette();
      const recent = document.querySelector('.palette-section[aria-label="Recent"]');
      expect(rowLabels(recent!)).toEqual(["Toggle sidebar"]);
    },
    LAUNCH_MS,
  );

  it(
    "is in the title bar's menu when the open tabs cannot be read",
    async () => {
      app.end();
      app = await launch({ hasUnreadableTabs: true });
      await chooseInTitleBarMenu("Quit Jotra");
      expect(quitRequests()).toBe(1);
    },
    LAUNCH_MS,
  );
});
