import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import type { Platform } from "../../lib/platform";

const h = vi.hoisted(() => ({ platform: "win" as Platform }));

vi.mock("../../lib/platform", async (original) => ({
  ...(await original<typeof import("../../lib/platform")>()),
  detectPlatform: () => h.platform,
  resolvePlatform: () => h.platform,
}));

// The host bridge itself is stood in for, so these cover the command Rust
// receives and not only the store's call.
const hostInvoke = vi.fn();
(globalThis as unknown as { window: Record<string, unknown> }).window.__TAURI_INTERNALS__ = {
  invoke: (cmd: string, args: unknown) => hostInvoke(cmd, args),
  transformCallback: (cb: unknown) => cb,
};

import { appMenuItems } from "../../components/TitleBar/AppMenu";
import {
  handleKeyDown,
  rebuildKeyMap,
  setKeybindingOverrides,
} from "../../commands/keybindings";
import { menuCommandsFor } from "../../commands/menu-commands";
import { rankWithQuery } from "../../commands/ranking";
import { registerCommand, unregisterCommand } from "../../commands/registry";
import { quitApp } from "../../services/tauri";
import { osWindowStore } from "../../stores/global/os-window";
import type { Command } from "../../types/commands";
import { APP_REGISTRATIONS } from "./app-registrations";

const APP_TSX = readFileSync(resolve(process.cwd(), "src/App.tsx"), "utf8");

/** `app.quit`, built from the words and the chord App.tsx registers it with. */
function quitCommand(): Command {
  const registration = APP_REGISTRATIONS.get("app.quit");
  expect(registration, "App.tsx registers app.quit").toBeDefined();
  return {
    id: "app.quit",
    label: registration!.label,
    keywords: registration!.keywords,
    keybinding: registration!.keybinding,
    scope: "app",
    global: true,
    execute: () => void osWindowStore.quit(),
  };
}

const ran: string[] = [];

function press(init: KeyboardEventInit): boolean {
  return handleKeyDown(new KeyboardEvent("keydown", init));
}

beforeEach(() => {
  hostInvoke.mockReset();
  hostInvoke.mockResolvedValue(undefined);
  ran.length = 0;
  h.platform = "win";
});

afterEach(() => {
  unregisterCommand("app.quit");
  unregisterCommand("note.today");
  setKeybindingOverrides({});
  rebuildKeyMap();
});

describe.each(["win", "linux"] as const)("Quit Jotra on %s", (platform) => {
  beforeEach(() => {
    h.platform = platform;
    registerCommand(quitCommand());
    rebuildKeyMap();
  });

  it("closes the app section of the menu, and choosing it asks Rust to quit", async () => {
    const app = menuCommandsFor(platform).filter((entry) => entry.menu === "app");
    const last = app[app.length - 1];
    expect(last).toMatchObject({ id: "app.quit", label: "Quit Jotra" });
    expect(app.filter((entry) => entry.group === last.group)).toEqual([last]);

    const item = appMenuItems().find((entry) => entry.label === "Quit Jotra");
    expect(item?.kbd).toBe("Ctrl+Q");
    item!.action();
    await Promise.resolve();

    expect(hostInvoke.mock.calls.map(([command]) => command)).toEqual(["quit_app"]);
  });

  it("answers Ctrl+Q wherever the focus is", () => {
    const field = document.body.appendChild(document.createElement("textarea"));
    field.focus();
    try {
      expect(press({ key: "q", code: "KeyQ", ctrlKey: true })).toBe(true);
    } finally {
      field.remove();
    }
    expect(hostInvoke).toHaveBeenCalledExactlyOnceWith("quit_app", {});
  });

  it("leaves Ctrl+A alone on a layout that prints A where Q is", () => {
    expect(press({ key: "a", code: "KeyQ", ctrlKey: true })).toBe(false);
    expect(hostInvoke).not.toHaveBeenCalled();
  });

  it("gives way to a command the person gave Ctrl+Q", () => {
    registerCommand({
      id: "note.today",
      label: "Today's file",
      scope: "app",
      global: true,
      execute: () => void ran.push("note.today"),
    });
    setKeybindingOverrides({ "note.today": "CmdOrCtrl+Q" });
    rebuildKeyMap();

    expect(press({ key: "q", code: "KeyQ", ctrlKey: true })).toBe(true);
    expect(ran).toEqual(["note.today"]);
    expect(hostInvoke).not.toHaveBeenCalled();
  });
});

describe("the Quit command", () => {
  it("is registered off macOS only, whose menu bar has its own", () => {
    expect(menuCommandsFor("mac").some((entry) => entry.id === "app.quit")).toBe(false);
    expect(APP_TSX).toMatch(
      /if \(resolvePlatform\(\) !== "mac"\) \{\s*registerCommand\(\{\s*id: "app\.quit",/,
    );
  });

  it("quits through the window store", () => {
    const at = APP_TSX.indexOf('id: "app.quit"');
    const literal = APP_TSX.slice(at, APP_TSX.indexOf("});", at));
    expect(literal).toContain("execute: () => void osWindowStore.quit(),");
    expect(literal).toContain("global: true,");
  });

  it("is found by the word Windows menus use", () => {
    expect(rankWithQuery([quitCommand()], "exit", {}).map((command) => command.id)).toEqual([
      "app.quit",
    ]);
  });
});

describe("the quit request", () => {
  it("logs one line when it does not reach Rust, and throws nothing", async () => {
    const error = vi.spyOn(console, "error").mockImplementation(() => {});
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    hostInvoke.mockRejectedValue(new Error("no host"));
    try {
      await expect(quitApp()).resolves.toBeUndefined();
      expect(error.mock.calls.length + warn.mock.calls.length).toBe(1);
    } finally {
      error.mockRestore();
      warn.mockRestore();
    }
  });
});
