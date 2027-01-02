import { describe, it, expect, afterEach, vi } from "vitest";
import { registerCommand, unregisterCommand } from "../../commands/registry";
import { rebuildKeyMap, handleKeyDown } from "../../commands/keybindings";
import { APP_REGISTRATIONS } from "./app-registrations";

// F6 needs fn on a Mac keyboard, so Focus other pane answers a second chord.

describe("Focus other pane", () => {
  afterEach(() => {
    unregisterCommand("pane.focusOther");
    rebuildKeyMap();
  });

  it("answers Option+Command+P, whose key types another character on a Mac", () => {
    const declared = APP_REGISTRATIONS.get("pane.focusOther")!;
    const execute = vi.fn();
    registerCommand({
      id: "pane.focusOther",
      label: "Focus other pane",
      keybinding: "F6",
      keybindingAliases: declared.aliases,
      scope: "app",
      global: true,
      execute,
    });
    rebuildKeyMap();

    handleKeyDown(
      new KeyboardEvent("keydown", { key: "π", code: "KeyP", metaKey: true, altKey: true, cancelable: true }),
    );

    expect(execute).toHaveBeenCalledTimes(1);
  });
});
