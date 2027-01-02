import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, it, expect, afterEach, vi } from "vitest";
import { Show, createEffect, createSignal, onCleanup } from "solid-js";
import { render, fireEvent, cleanup } from "@solidjs/testing-library";
import ContextMenu, {
  showAnchoredMenu,
  showContextMenu,
  hideContextMenu,
  isMenuOpenFor,
} from "../../components/ContextMenu/ContextMenu";
import { isContextMenuOpen } from "../../lib/context-menu-open";
import { installFocusTrap } from "../../lib/focus-trap";

const nextTask = () => new Promise<void>((done) => setTimeout(done, 0));
const nextFrame = () => new Promise<void>((done) => requestAnimationFrame(() => done()));

afterEach(() => {
  hideContextMenu();
  cleanup();
});

// A trigger button plus the singleton menu, mirroring how the status-bar chip
// opens an anchored menu on a left click.
function Harness() {
  let btn!: HTMLButtonElement;
  return (
    <>
      <button
        ref={btn}
        onClick={() =>
          showAnchoredMenu(
            btn.getBoundingClientRect(),
            [{ label: "Item A", action: () => {} }],
            btn,
          )
        }
      >
        open
      </button>
      <ContextMenu />
    </>
  );
}

describe("ContextMenu anchored open", () => {
  it("stays open after the click that opened it", () => {
    const { getByText, container } = render(() => <Harness />);
    fireEvent.click(getByText("open"));
    // The bug: the same delegated click would close the menu instantly.
    expect(container.querySelector(".context-menu")).not.toBeNull();
  });

  it("closes on a genuine outside click once the listener is armed", async () => {
    const { getByText, container } = render(() => <Harness />);
    fireEvent.click(getByText("open"));
    expect(container.querySelector(".context-menu")).not.toBeNull();
    // Arm the deferred outside-click listener.
    await nextTask();
    fireEvent.click(document.body);
    expect(container.querySelector(".context-menu")).toBeNull();
  });

  it("closes on Escape", () => {
    const { getByText, container } = render(() => <Harness />);
    fireEvent.click(getByText("open"));
    const menu = container.querySelector(".context-menu")!;
    fireEvent.keyDown(menu, { key: "Escape" });
    expect(container.querySelector(".context-menu")).toBeNull();
  });
});

describe("ContextMenu separator items stay clickable", () => {
  // `separator: true` draws a divider above an item; it never meant the item
  // itself is a divider. Reading it that way made every group-opening item dead
  // on arrival: Spelling settings, Close all tabs, Clear all history.
  it("closes on Escape even when focus stayed outside the menu", () => {
    const { getByText, container } = render(() => <Harness />);
    fireEvent.click(getByText("open"));
    expect(container.querySelector(".context-menu")).not.toBeNull();
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(container.querySelector(".context-menu")).toBeNull();
  });

  it("closes when the user types elsewhere, without eating the key", () => {
    const { getByText, container } = render(() => <Harness />);
    fireEvent.click(getByText("open"));
    const outside = document.createElement("textarea");
    document.body.appendChild(outside);
    const notCancelled = fireEvent.keyDown(outside, { key: "a" });
    expect(notCancelled).toBe(true);
    expect(container.querySelector(".context-menu")).toBeNull();
    outside.remove();
  });

  it("runs the action of an item that opens a group", () => {
    const action = vi.fn();
    const { container, getByText } = render(() => <ContextMenu />);
    showContextMenu(0, 0, [
      { label: "Turn off spelling", action: () => {} },
      { label: "Spelling settings", action, separator: true },
    ]);
    fireEvent.click(getByText("Spelling settings"));
    expect(action).toHaveBeenCalledTimes(1);
    expect(container.querySelector(".context-menu")).toBeNull();
  });

  // The menu goes before the row it ran: a row that opens a layer of its own
  // takes the focus, and a restore that happens afterwards steals it back and
  // leaves the new layer with no keyboard exit.
  it("hands the focus to a row that opens a layer, by click", () => {
    const opened = document.createElement("button");
    document.body.appendChild(opened);
    const trigger = document.createElement("button");
    document.body.appendChild(trigger);
    trigger.focus();

    const { getByText } = render(() => <ContextMenu />);
    showAnchoredMenu(
      trigger.getBoundingClientRect(),
      [{ label: "Review fixes…", action: () => opened.focus() }],
      trigger,
    );
    fireEvent.click(getByText("Review fixes…"));

    expect(document.activeElement).toBe(opened);
    opened.remove();
    trigger.remove();
  });

  it("hands the focus to a row that opens a layer, by keyboard", () => {
    const opened = document.createElement("button");
    document.body.appendChild(opened);
    const trigger = document.createElement("button");
    document.body.appendChild(trigger);
    trigger.focus();

    render(() => <ContextMenu />);
    showAnchoredMenu(
      trigger.getBoundingClientRect(),
      [{ label: "Review fixes…", action: () => opened.focus() }],
      trigger,
    );
    fireEvent.keyDown(document.querySelector(".context-menu")!, { key: "Enter" });

    expect(document.activeElement).toBe(opened);
    opened.remove();
    trigger.remove();
  });

  it("still hands the focus back when the row opens nothing", () => {
    const trigger = document.createElement("button");
    document.body.appendChild(trigger);

    const { getByText } = render(() => <ContextMenu />);
    showAnchoredMenu(
      trigger.getBoundingClientRect(),
      [{ label: "Turn off spelling", action: () => {} }],
      trigger,
    );
    fireEvent.click(getByText("Turn off spelling"));

    expect(document.activeElement).toBe(trigger);
    trigger.remove();
  });

  it("still draws the divider and still skips disabled items", () => {
    const action = vi.fn();
    const { container, getByText } = render(() => <ContextMenu />);
    showContextMenu(0, 0, [
      { label: "Live", action: () => {} },
      { label: "Not reachable", action, disabled: true, separator: true },
    ]);
    expect(container.querySelector(".context-menu-separator")).not.toBeNull();
    fireEvent.click(getByText("Not reachable"));
    expect(action).not.toHaveBeenCalled();
  });

  // A right-click on a tree row opens the menu on the row the keyboard is on,
  // and Escape has to put the user back there rather than on the body.
  it("hands focus back to the row it was opened from", () => {
    render(() => <ContextMenu />);
    const row = document.createElement("div");
    row.tabIndex = 0;
    document.body.append(row);
    row.focus();

    showContextMenu(0, 0, [{ label: "Rename", action: () => {} }]);
    (document.activeElement as HTMLElement | null)?.blur();

    fireEvent.keyDown(document.querySelector(".context-menu")!, { key: "Escape" });
    expect(document.activeElement).toBe(row);
    row.remove();
  });

  // Where the focus goes back to and which control owns the menu are two
  // different things. A right-click anywhere captures the focused element for
  // the restore; that element did not open the menu and must not be told it did.
  it("never calls a cursor menu the focused control's own", () => {
    const chip = document.createElement("button");
    document.body.append(chip);
    chip.focus();

    render(() => <ContextMenu />);
    showContextMenu(0, 0, [{ label: "Rename", action: () => {} }]);

    expect(isMenuOpenFor(chip)).toBe(false);

    fireEvent.keyDown(document.querySelector(".context-menu")!, { key: "Escape" });
    expect(document.activeElement).toBe(chip);
    chip.remove();
  });

  it("calls an anchored menu the control that opened it", () => {
    const chip = document.createElement("button");
    document.body.append(chip);

    render(() => <ContextMenu />);
    showAnchoredMenu(chip.getBoundingClientRect(), [{ label: "Rename", action: () => {} }], chip);

    expect(isMenuOpenFor(chip)).toBe(true);
    hideContextMenu();
    expect(isMenuOpenFor(chip)).toBe(false);
    chip.remove();
  });

  it("hands focus nowhere when the menu was opened from the page itself", () => {
    render(() => <ContextMenu />);
    (document.activeElement as HTMLElement | null)?.blur();
    showContextMenu(0, 0, [{ label: "Rename", action: () => {} }]);
    fireEvent.keyDown(document.querySelector(".context-menu")!, { key: "Escape" });
    expect(document.activeElement).toBe(document.body);
  });

  it("gives keyboard focus to a separator item", () => {
    const action = vi.fn();
    render(() => <ContextMenu />);
    showContextMenu(0, 0, [
      { label: "First", action: () => {} },
      { label: "Second", action, separator: true },
    ]);
    const menu = document.querySelector(".context-menu")!;
    fireEvent.keyDown(menu, { key: "ArrowDown" });
    fireEvent.keyDown(menu, { key: "Enter" });
    expect(action).toHaveBeenCalledTimes(1);
  });
});

describe("ContextMenu rows", () => {
  // ADR-027: `separator` draws a divider above the row. The row itself stays a
  // normal entry, so retokenising the sheet must not turn it into a spacer.
  it("keeps a separator row activatable by click and by keyboard", () => {
    const click = vi.fn();
    const keyboard = vi.fn();
    const { container, getByText, unmount } = render(() => <ContextMenu />);
    showContextMenu(0, 0, [
      { label: "Plain", action: () => {} },
      { label: "After a divider", action: click, separator: true },
    ]);
    const row = getByText("After a divider").closest("button")!;
    expect(row.disabled).toBe(false);
    expect(row.classList.contains("context-menu-item")).toBe(true);
    expect(container.querySelector(".context-menu-separator")).not.toBeNull();
    fireEvent.click(row);
    expect(click).toHaveBeenCalledTimes(1);
    unmount();

    render(() => <ContextMenu />);
    showContextMenu(0, 0, [
      { label: "Plain", action: () => {} },
      { label: "After a divider", action: keyboard, separator: true },
    ]);
    const menu = document.querySelector(".context-menu")!;
    fireEvent.keyDown(menu, { key: "ArrowDown" });
    fireEvent.keyDown(menu, { key: "Enter" });
    expect(keyboard).toHaveBeenCalledTimes(1);
  });

  it("marks a destructive row with the danger class", () => {
    const { getByText } = render(() => <ContextMenu />);
    showContextMenu(0, 0, [
      { label: "Rename", action: () => {} },
      { label: "Delete", action: () => {}, danger: true },
    ]);
    expect(getByText("Rename").closest("button")!.classList.contains("context-menu-danger")).toBe(
      false,
    );
    expect(getByText("Delete").closest("button")!.classList.contains("context-menu-danger")).toBe(
      true,
    );
  });

  it("renders a leading glyph only for a row that asks for one", () => {
    const { getByText } = render(() => <ContextMenu />);
    showContextMenu(0, 0, [
      { label: "With glyph", action: () => {}, icon: "trash" },
      { label: "Text only", action: () => {} },
    ]);
    expect(getByText("With glyph").closest("button")!.querySelector("svg")).not.toBeNull();
    expect(getByText("Text only").closest("button")!.querySelector("svg")).toBeNull();
  });
});

describe("ContextMenu viewport clamping", () => {
  it("flips back over the cursor near the right and bottom edges", () => {
    const { container } = render(() => <ContextMenu />);
    // jsdom reports a zero-sized box, so stub a realistic one.
    const rect = { width: 200, height: 150 } as DOMRect;
    const original = Element.prototype.getBoundingClientRect;
    Element.prototype.getBoundingClientRect = function (this: Element) {
      return this.classList?.contains("context-menu") ? rect : original.call(this);
    };

    try {
      showContextMenu(window.innerWidth - 10, window.innerHeight - 10, [
        { label: "Copy", action: () => {} },
      ]);
      const el = container.querySelector<HTMLElement>(".context-menu")!;
      const left = Number.parseFloat(el.style.left);
      const top = Number.parseFloat(el.style.top);
      expect(left + rect.width).toBeLessThanOrEqual(window.innerWidth);
      expect(top + rect.height).toBeLessThanOrEqual(window.innerHeight);
    } finally {
      Element.prototype.getBoundingClientRect = original;
    }
  });

  it("leaves a menu that fits exactly where it was asked for", () => {
    const { container } = render(() => <ContextMenu />);
    showContextMenu(10, 20, [{ label: "Copy", action: () => {} }]);
    const el = container.querySelector<HTMLElement>(".context-menu")!;
    expect(el.style.left).toBe("10px");
    expect(el.style.top).toBe("20px");
  });

  it("flips below the anchor when there is no room above", () => {
    // A misspelled word on the first line: opening upward would put the menu
    // over the tab bar.
    const { container } = render(() => <ContextMenu />);
    const rect = { width: 200, height: 150 } as DOMRect;
    const original = Element.prototype.getBoundingClientRect;
    Element.prototype.getBoundingClientRect = function (this: Element) {
      return this.classList?.contains("context-menu") ? rect : original.call(this);
    };

    try {
      const word = new DOMRect(120, 90, 60, 18);
      // Editor area starts below the chrome.
      const bounds = new DOMRect(0, 80, window.innerWidth, window.innerHeight - 80);
      showAnchoredMenu(word, [{ label: "organic", action: () => {} }], undefined, bounds);

      const el = container.querySelector<HTMLElement>(".context-menu")!;
      const top = Number.parseFloat(el.style.top);
      // Below the word, and never above the editor's top edge.
      expect(top).toBeGreaterThanOrEqual(word.bottom);
      expect(top).toBeGreaterThanOrEqual(bounds.top);
    } finally {
      Element.prototype.getBoundingClientRect = original;
    }
  });

  it("still opens above the anchor when there is room", () => {
    const { container } = render(() => <ContextMenu />);
    const rect = { width: 200, height: 100 } as DOMRect;
    const original = Element.prototype.getBoundingClientRect;
    Element.prototype.getBoundingClientRect = function (this: Element) {
      return this.classList?.contains("context-menu") ? rect : original.call(this);
    };

    try {
      // A status-bar chip near the bottom of the window.
      const chip = new DOMRect(20, window.innerHeight - 30, 80, 20);
      showAnchoredMenu(chip, [{ label: "Proofread", action: () => {} }]);
      const el = container.querySelector<HTMLElement>(".context-menu")!;
      const top = Number.parseFloat(el.style.top);
      expect(top + rect.height).toBeLessThanOrEqual(chip.top);
    } finally {
      Element.prototype.getBoundingClientRect = original;
    }
  });

  it("keeps a cursor menu inside the bounds it was given", () => {
    const { container } = render(() => <ContextMenu />);
    const rect = { width: 200, height: 150 } as DOMRect;
    const original = Element.prototype.getBoundingClientRect;
    Element.prototype.getBoundingClientRect = function (this: Element) {
      return this.classList?.contains("context-menu") ? rect : original.call(this);
    };

    try {
      const bounds = new DOMRect(0, 80, 500, 400);
      showContextMenu(490, 470, [{ label: "Copy", action: () => {} }], bounds);
      const el = container.querySelector<HTMLElement>(".context-menu")!;
      const left = Number.parseFloat(el.style.left);
      const top = Number.parseFloat(el.style.top);
      expect(left).toBeGreaterThanOrEqual(bounds.left);
      expect(left + rect.width).toBeLessThanOrEqual(bounds.right);
      expect(top).toBeGreaterThanOrEqual(bounds.top);
      expect(top + rect.height).toBeLessThanOrEqual(bounds.bottom);
    } finally {
      Element.prototype.getBoundingClientRect = original;
    }
  });

  it("renders a shortcut hint when one is given", () => {
    const { getByText } = render(() => <ContextMenu />);
    showContextMenu(0, 0, [{ label: "Copy", action: () => {}, kbd: "⌘C" }]);
    expect(getByText("⌘C")).not.toBeNull();
  });
});

describe("ContextMenu cursor open (right-click call site)", () => {
  it("opens at cursor coordinates and still dismisses on an outside click", async () => {
    const { container } = render(() => <ContextMenu />);
    showContextMenu(10, 20, [{ label: "Rename", action: () => {} }]);
    const el = container.querySelector<HTMLElement>(".context-menu");
    expect(el).not.toBeNull();
    expect(el!.style.left).toBe("10px");
    expect(el!.style.top).toBe("20px");
    await nextTask();
    fireEvent.click(document.body);
    expect(container.querySelector(".context-menu")).toBeNull();
  });
});

describe("ContextMenu open state for stores", () => {
  it("is open from a cursor open until hideContextMenu", () => {
    expect(isContextMenuOpen()).toBe(false);
    showContextMenu(10, 20, [{ label: "Rename", action: () => {} }]);
    expect(isContextMenuOpen()).toBe(true);
    hideContextMenu();
    expect(isContextMenuOpen()).toBe(false);
  });

  it("is open from an anchored open until the menu closes itself on Escape", () => {
    const { getByText, container } = render(() => <Harness />);
    fireEvent.click(getByText("open"));
    expect(isContextMenuOpen()).toBe(true);
    fireEvent.keyDown(container.querySelector(".context-menu")!, { key: "Escape" });
    expect(container.querySelector(".context-menu")).toBeNull();
    expect(isContextMenuOpen()).toBe(false);
  });
});

describe("ContextMenu platform chrome", () => {
  const CSS = readFileSync(
    resolve(__dirname, "../../components/ContextMenu/ContextMenu.css"),
    "utf8",
  ).replace(/\/\*[\s\S]*?\*\//g, "");

  function declarations(selector: string): Map<string, string> {
    for (const [, list, body] of CSS.matchAll(/([^{}]+)\{([^}]*)\}/g)) {
      if (!list.split(",").some((s) => s.trim() === selector)) continue;
      const found = new Map<string, string>();
      for (const line of body.split(";")) {
        const [property, ...rest] = line.split(":");
        if (rest.length === 0) continue;
        found.set(property.trim(), rest.join(":").trim());
      }
      return found;
    }
    throw new Error(`no rule for ${selector}`);
  }

  const THEME = readFileSync(
    resolve(__dirname, "../../styles/generated/theme.css"),
    "utf8",
  );

  function layer(name: string): number {
    const value = THEME.match(new RegExp(`--jotra-z-${name}:\\s*(\\d+)`))?.[1];
    if (value === undefined) throw new Error(`no layer named ${name}`);
    return Number(value);
  }

  /** What a z-index comes to: a layer, or a step off one. */
  function stacking(selector: string): number {
    const value = declarations(selector).get("z-index") ?? "";
    const spent = /^(?:calc\()?var\(--jotra-z-([a-z-]+)\)(?: ([+-]) (\d+)\))?$/.exec(value);
    if (spent === null) throw new Error(`no layer in ${value}`);
    const [, name, sign, step] = spent;
    return layer(name) + (step === undefined ? 0 : Number(`${sign}${step}`));
  }

  // A field in a dialog or the palette opens its menu too. Under either of them
  // the menu is out of sight and still has the keyboard.
  it("sits above the palette and every dialog, and under the toasts", () => {
    expect(stacking(".context-menu")).toBeGreaterThan(layer("palette"));
    expect(stacking(".context-menu")).toBeGreaterThan(layer("modal"));
    expect(stacking(".context-menu")).toBeLessThan(layer("toast"));
  });

  it("gives the Windows flyout its 1px stroke", () => {
    expect(declarations(':root[data-platform="win"] .context-menu').get("border")).toBe(
      "1px solid var(--jotra-win-stroke)",
    );
  });

  it("takes the sheet and row radii from the platform tokens", () => {
    expect(declarations(".context-menu").get("border-radius")).toBe("var(--jotra-r-popover)");
    expect(declarations(".context-menu-item").get("border-radius")).toBe("var(--jotra-r-row)");
  });

  it("keeps GNOME rows at the 32px minimum", () => {
    const row = declarations(':root[data-platform="linux"] .context-menu-item');
    expect(row.get("min-height")).toBe("32px");
    expect(row.get("padding")).toBe("0 var(--jotra-space-4)");
  });

  it("fills the selected row on every platform", () => {
    expect(declarations(".context-menu-item.is-selected").get("background")).toBe(
      "var(--jotra-bg-hover)",
    );
    expect(
      declarations(':root[data-platform="linux"] .context-menu-item.is-selected').get("background"),
    ).toBe("color-mix(in srgb, var(--jotra-fg) 10%, transparent)");
  });

  it("keeps a destructive row red while it is selected or focused", () => {
    for (const selector of [".context-menu-danger.is-selected", ".context-menu-danger:focus-visible"]) {
      expect(declarations(selector).get("color"), selector).toBe("var(--jotra-danger)");
    }
  });

  it("fills no row but the selected one, whatever the pointer rests on", () => {
    expect(
      declarations(".context-menu.has-selection .context-menu-item:hover:not(.is-selected)").get(
        "background",
      ),
    ).toBe("none");
  });
});

describe("ContextMenu selection", () => {
  function rows(): HTMLButtonElement[] {
    return [...document.querySelectorAll<HTMLButtonElement>(".context-menu-item")];
  }

  function selected(): (string | null)[] {
    return [...document.querySelectorAll(".context-menu-item.is-selected")].map(
      (row) => row.textContent,
    );
  }

  function menuOf(labels: string[], ran: string[] = []) {
    return labels.map((label) => ({ label, action: () => void ran.push(label) }));
  }

  it("runs the row under the pointer on Enter, not the first one", async () => {
    const ran: string[] = [];
    render(() => <ContextMenu />);
    showContextMenu(0, 0, menuOf(["Open", "Rename", "Move to Trash"], ran));
    await nextFrame();

    fireEvent.pointerMove(rows()[2], { clientX: 40, clientY: 70 });
    await nextFrame();
    expect(document.activeElement).toBe(rows()[2]);

    fireEvent.keyDown(rows()[2], { key: "Enter" });
    expect(ran).toEqual(["Move to Trash"]);
  });

  it("moves one selection with the pointer and the arrow keys", async () => {
    render(() => <ContextMenu />);
    showContextMenu(0, 0, menuOf(["Open", "Rename", "Move to Trash"]));
    await nextFrame();
    expect(selected()).toEqual(["Open"]);

    fireEvent.pointerMove(rows()[2], { clientX: 40, clientY: 70 });
    expect(selected()).toEqual(["Move to Trash"]);

    fireEvent.keyDown(rows()[2], { key: "ArrowUp" });
    expect(selected()).toEqual(["Rename"]);

    fireEvent.pointerMove(rows()[0], { clientX: 40, clientY: 10 });
    expect(selected()).toEqual(["Open"]);
    expect(document.querySelector(".context-menu")!.classList.contains("has-selection")).toBe(true);
  });

  it("passes over a row that runs nothing", () => {
    render(() => <ContextMenu />);
    showContextMenu(0, 0, [
      { label: "Open", action: () => {} },
      { label: "Paste", action: () => {}, disabled: true },
      { label: "Files over 5 MB open in large-file mode.", action: () => {}, note: true },
    ]);
    fireEvent.pointerMove(rows()[1], { clientX: 40, clientY: 40 });
    fireEvent.pointerMove(rows()[2], { clientX: 40, clientY: 70 });
    expect(selected()).toEqual(["Open"]);
  });

  it("takes no focus from the field a keepFocus menu opened over", async () => {
    const field = document.createElement("textarea");
    document.body.append(field);
    field.focus();
    render(() => <ContextMenu />);
    showAnchoredMenu(new DOMRect(10, 10, 30, 16), menuOf(["the", "tea"]), undefined, undefined, {
      keepFocus: true,
    });

    fireEvent.pointerMove(rows()[1], { clientX: 40, clientY: 40 });
    await nextFrame();
    expect(document.activeElement).toBe(field);
    expect(selected()).toEqual([]);

    // The arrow keys put the keyboard in the menu; the pointer then leads there too.
    fireEvent.keyDown(field, { key: "ArrowDown" });
    await nextFrame();
    fireEvent.pointerMove(rows()[1], { clientX: 41, clientY: 41 });
    await nextFrame();
    expect(document.activeElement).toBe(rows()[1]);
    expect(selected()).toEqual(["tea"]);
    field.remove();
  });

  // WebKit repeats the last move when the rows scroll under a still pointer.
  it("keeps the arrow keys' row when the menu scrolls under a still pointer", () => {
    render(() => <ContextMenu />);
    showContextMenu(0, 0, menuOf(["Cut", "Copy", "Paste", "Select all"]));
    const menu = document.querySelector(".context-menu")!;
    const at = { clientX: 40, clientY: 40 };
    fireEvent.pointerMove(rows()[1], at);

    fireEvent.keyDown(menu, { key: "ArrowDown" });
    fireEvent.keyDown(menu, { key: "ArrowDown" });
    fireEvent.scroll(menu);
    fireEvent.pointerMove(rows()[0], at);
    expect(selected()).toEqual(["Select all"]);

    fireEvent.pointerMove(rows()[0], { clientX: 40, clientY: 41 });
    expect(selected()).toEqual(["Cut"]);
  });

  // A row that arrives under a still pointer is entered in every engine, and
  // WebKit sends a move as well.
  it("follows the rows a wheel scrolls under the pointer", () => {
    render(() => <ContextMenu />);
    showContextMenu(0, 0, menuOf(["Cut", "Copy", "Paste"]));
    const menu = document.querySelector(".context-menu")!;
    const at = { clientX: 40, clientY: 40 };
    fireEvent.pointerMove(rows()[0], at);

    fireEvent.keyDown(menu, { key: "ArrowDown" });
    fireEvent.wheel(menu);
    fireEvent(rows()[2], new PointerEvent("pointerenter", at));
    expect(selected()).toEqual(["Paste"]);

    fireEvent.keyDown(menu, { key: "ArrowUp" });
    fireEvent.wheel(menu);
    fireEvent.pointerMove(rows()[0], at);
    expect(selected()).toEqual(["Cut"]);
  });

  it("keeps the first row when the menu opens under a still pointer", () => {
    render(() => <ContextMenu />);
    showContextMenu(0, 0, menuOf(["Cut", "Copy", "Paste"]));
    fireEvent(rows()[1], new PointerEvent("pointerenter", { clientX: 40, clientY: 40 }));
    expect(selected()).toEqual(["Cut"]);
  });

  it("selects the row a screen reader put the focus on", () => {
    const ran: string[] = [];
    render(() => <ContextMenu />);
    showContextMenu(0, 0, menuOf(["Open", "Rename"], ran));
    rows()[1].focus();
    fireEvent.keyDown(rows()[1], { key: "Enter" });
    expect(ran).toEqual(["Rename"]);
  });

  it("puts the focus in a menu opened over another one", async () => {
    render(() => <ContextMenu />);
    showContextMenu(0, 0, menuOf(["Open"]));
    await nextFrame();
    showContextMenu(20, 20, menuOf(["Rename"]));
    await nextFrame();
    expect(document.activeElement).toBe(rows()[0]);
    expect(rows()[0].textContent).toBe("Rename");
  });

  it("goes back to where the first menu came from when the one over it closes", async () => {
    const row = document.createElement("button");
    document.body.append(row);
    row.focus();
    render(() => <ContextMenu />);
    showContextMenu(0, 0, menuOf(["Open"]));
    await nextFrame();
    showContextMenu(20, 20, menuOf(["Rename"]));
    await nextFrame();
    fireEvent.keyDown(rows()[0], { key: "Escape" });
    expect(document.activeElement).toBe(row);
    row.remove();
  });

  it("leaves the keyboard where an outside click put it", async () => {
    const chip = document.createElement("button");
    const field = document.createElement("textarea");
    document.body.append(chip, field);
    chip.focus();
    render(() => <ContextMenu />);
    showAnchoredMenu(chip.getBoundingClientRect(), menuOf(["Spell check"]), chip);
    await nextFrame();
    await nextTask();
    expect(document.activeElement).toBe(rows()[0]);

    field.focus();
    fireEvent.click(field);
    expect(document.querySelector(".context-menu")).toBeNull();
    expect(document.activeElement).toBe(field);
    chip.remove();
    field.remove();
  });
});

describe("ContextMenu explanation rows", () => {
  function description(el: Element | null): string[] {
    const ids = el?.getAttribute("aria-describedby")?.split(" ") ?? [];
    return ids.map((id) => document.getElementById(id)?.textContent ?? "");
  }

  const NOTES = ["Files over 5 MB open in large-file mode.", "Not in search results."];
  const noteRows = NOTES.map((label) => ({ label, note: true, action: () => {} }));

  it("takes the focus itself, described by its text, when no row is an action", async () => {
    const chip = document.createElement("button");
    document.body.append(chip);
    chip.focus();
    render(() => <ContextMenu />);
    showAnchoredMenu(chip.getBoundingClientRect(), noteRows, chip);
    await nextFrame();

    const menu = document.querySelector<HTMLElement>(".context-menu")!;
    expect(document.activeElement).toBe(menu);
    expect(menu.hasAttribute("data-jotra-focus-silent")).toBe(true);
    expect(description(menu)).toEqual(NOTES);

    fireEvent.keyDown(menu, { key: "Escape" });
    expect(document.querySelector(".context-menu")).toBeNull();
    expect(document.activeElement).toBe(chip);
    chip.remove();
  });

  it("describes the first action by the text above it", async () => {
    render(() => <ContextMenu />);
    showContextMenu(0, 0, [
      ...noteRows,
      { label: "Wrap lines", action: () => {} },
      { label: "Highlight syntax", action: () => {} },
    ]);
    await nextFrame();

    expect(document.activeElement?.textContent).toBe("Wrap lines");
    expect(description(document.activeElement)).toEqual(NOTES);
    expect(description(document.activeElement!.nextElementSibling)).toEqual([]);
    expect(document.querySelector(".context-menu")!.hasAttribute("aria-describedby")).toBe(false);
  });

  it("describes nothing in a menu that explains nothing", async () => {
    render(() => <ContextMenu />);
    showContextMenu(0, 0, [{ label: "Rename", action: () => {} }]);
    await nextFrame();
    expect(document.activeElement?.hasAttribute("aria-describedby")).toBe(false);
  });
});

describe("ContextMenu keepFocus", () => {
  function focusedField(): HTMLTextAreaElement {
    const field = document.createElement("textarea");
    document.body.append(field);
    field.focus();
    return field;
  }

  function openKeepingFocus(items = [
    { label: "the", action: () => {} },
    { label: "tea", action: () => {} },
    { label: "Add to dictionary", action: () => {}, separator: true },
  ]) {
    showAnchoredMenu(new DOMRect(10, 10, 30, 16), items, undefined, undefined, { keepFocus: true });
  }

  function rows(): HTMLButtonElement[] {
    return [...document.querySelectorAll<HTMLButtonElement>(".context-menu-item")];
  }

  it("leaves the focus where it was when the menu opens", async () => {
    const field = focusedField();
    render(() => <ContextMenu />);
    openKeepingFocus();
    await nextFrame();
    expect(document.querySelector(".context-menu")).not.toBeNull();
    expect(document.activeElement).toBe(field);
    field.remove();
  });

  it("closes on a key meant for the focused element and lets it through", () => {
    const field = focusedField();
    render(() => <ContextMenu />);
    openKeepingFocus();
    const notCancelled = fireEvent.keyDown(field, { key: "c", metaKey: true });
    expect(notCancelled).toBe(true);
    expect(document.querySelector(".context-menu")).toBeNull();
    expect(document.activeElement).toBe(field);
    field.remove();
  });

  it("closes on a non-printable key too and lets it through", () => {
    const field = focusedField();
    render(() => <ContextMenu />);
    openKeepingFocus();
    expect(fireEvent.keyDown(field, { key: "ArrowLeft" })).toBe(true);
    expect(document.querySelector(".context-menu")).toBeNull();
    field.remove();
  });

  it("stays open on a bare modifier", () => {
    const field = focusedField();
    render(() => <ContextMenu />);
    openKeepingFocus();
    for (const key of ["Meta", "Control", "Alt", "Shift", "CapsLock"]) {
      expect(fireEvent.keyDown(field, { key }), key).toBe(true);
    }
    expect(document.querySelector(".context-menu")).not.toBeNull();
    expect(document.activeElement).toBe(field);
    field.remove();
  });

  it("closes on Escape and consumes it, leaving the focus in place", () => {
    const field = focusedField();
    const reached = vi.fn();
    field.addEventListener("keydown", reached);
    render(() => <ContextMenu />);
    openKeepingFocus();
    expect(fireEvent.keyDown(field, { key: "Escape" })).toBe(false);
    expect(reached).not.toHaveBeenCalled();
    expect(document.querySelector(".context-menu")).toBeNull();
    expect(document.activeElement).toBe(field);
    field.remove();
  });

  it("moves the focus to the first row on ArrowDown, and Escape hands it back", async () => {
    const field = focusedField();
    render(() => <ContextMenu />);
    openKeepingFocus();
    expect(fireEvent.keyDown(field, { key: "ArrowDown" })).toBe(false);
    await nextFrame();
    expect(document.activeElement).toBe(rows()[0]);

    fireEvent.keyDown(rows()[0], { key: "Escape" });
    expect(document.querySelector(".context-menu")).toBeNull();
    expect(document.activeElement).toBe(field);
    field.remove();
  });

  it("moves the focus to the last row on ArrowUp, and a row run there hands it back", async () => {
    const field = focusedField();
    const action = vi.fn();
    render(() => <ContextMenu />);
    openKeepingFocus([
      { label: "the", action: () => {} },
      { label: "Add to dictionary", action, separator: true },
    ]);
    expect(fireEvent.keyDown(field, { key: "ArrowUp" })).toBe(false);
    await nextFrame();
    const last = rows()[1];
    expect(document.activeElement).toBe(last);

    fireEvent.keyDown(last, { key: "Enter" });
    expect(action).toHaveBeenCalledTimes(1);
    expect(document.activeElement).toBe(field);
    field.remove();
  });

  it("keeps a row's mousedown from taking the focus, and runs the row on click", () => {
    const field = focusedField();
    const action = vi.fn();
    render(() => <ContextMenu />);
    openKeepingFocus([{ label: "the", action }]);
    const row = rows()[0];
    expect(fireEvent.mouseDown(row)).toBe(false);
    fireEvent.click(row);
    expect(action).toHaveBeenCalledTimes(1);
    expect(document.activeElement).toBe(field);
    field.remove();
  });

  it("leaves the focus on whatever an outside click focused", async () => {
    const field = focusedField();
    const elsewhere = document.createElement("input");
    document.body.append(elsewhere);
    render(() => <ContextMenu />);
    openKeepingFocus();
    await nextTask();
    elsewhere.focus();
    fireEvent.click(elsewhere);
    expect(document.querySelector(".context-menu")).toBeNull();
    expect(document.activeElement).toBe(elsewhere);
    field.remove();
    elsewhere.remove();
  });

  it("is never the trigger's menu", () => {
    const field = focusedField();
    render(() => <ContextMenu />);
    openKeepingFocus();
    expect(isMenuOpenFor(field)).toBe(false);
    field.remove();
  });
});

describe("ContextMenu default focus", () => {
  it("still moves the focus to the first row of an anchored menu", async () => {
    const trigger = document.createElement("button");
    document.body.append(trigger);
    trigger.focus();
    render(() => <ContextMenu />);
    showAnchoredMenu(trigger.getBoundingClientRect(), [{ label: "Item A", action: () => {} }], trigger);
    await nextFrame();
    expect(document.activeElement).toBe(document.querySelector(".context-menu-item"));
    trigger.remove();
  });

  it("still moves the focus to the first row of a cursor menu", async () => {
    const field = document.createElement("textarea");
    document.body.append(field);
    field.focus();
    render(() => <ContextMenu />);
    showContextMenu(0, 0, [{ label: "Copy", action: () => {} }]);
    await nextFrame();
    expect(document.activeElement).toBe(document.querySelector(".context-menu-item"));
    field.remove();
  });

  it("still lets a row's mousedown through", () => {
    render(() => <ContextMenu />);
    showContextMenu(0, 0, [{ label: "Copy", action: () => {} }]);
    expect(fireEvent.mouseDown(document.querySelector(".context-menu-item")!)).toBe(true);
  });

  it("still stays open on a non-printable key outside it", () => {
    const field = document.createElement("textarea");
    document.body.append(field);
    render(() => <ContextMenu />);
    showContextMenu(0, 0, [{ label: "Copy", action: () => {} }]);
    fireEvent.keyDown(field, { key: "ArrowLeft" });
    expect(document.querySelector(".context-menu")).not.toBeNull();
    field.remove();
  });
});

describe("ContextMenu opened with Control on a Mac", () => {
  // The main button with Control opens the menu on the press, and WebKit ends
  // the press in a click all the same.
  const CONTROL = { button: 0, ctrlKey: true };

  function press(target: Element, init: MouseEventInit = {}, count = 1) {
    fireEvent.pointerDown(target, { ...init, detail: count });
    fireEvent.mouseDown(target, { ...init, detail: count });
    if (init.ctrlKey) fireEvent.contextMenu(target, { ...init, buttons: 1 });
  }

  function letGo(target: Element, init: MouseEventInit = {}, count = 1) {
    fireEvent.pointerUp(target, { ...init, detail: count });
    fireEvent.mouseUp(target, { ...init, detail: count });
    fireEvent.click(target, { ...init, detail: count });
    if (count === 2) fireEvent.dblClick(target, { ...init, detail: count });
  }

  /** Held for as long as the outside-click listener takes to be there. */
  async function controlClick(target: Element, count = 1) {
    press(target, CONTROL, count);
    await nextTask();
    letGo(target, CONTROL, count);
  }

  function openPage() {
    const ran: string[] = [];
    function Tab(props: { name: string }) {
      return (
        <button
          onClick={() => void ran.push(props.name)}
          onDblClick={() => void ran.push(`${props.name} twice`)}
          onContextMenu={(e) => {
            e.preventDefault();
            const label = `Close ${props.name}`;
            showContextMenu(e.clientX, e.clientY, [{ label, action: () => void ran.push(label) }]);
          }}
        >
          {props.name}
        </button>
      );
    }
    const { getByText } = render(() => (
      <>
        <Tab name="alpha" />
        <Tab name="beta" />
        <button onClick={() => void ran.push("New file")}>New file</button>
        <ContextMenu />
      </>
    ));
    return { ran, getByText };
  }

  function rows(): (string | null)[] {
    return [...document.querySelectorAll(".context-menu-item")].map((row) => row.textContent);
  }

  it("stays open once the button is let go, and clicks nothing under it", async () => {
    const { ran, getByText } = openPage();
    await controlClick(getByText("beta"));
    expect(rows()).toEqual(["Close beta"]);
    expect(ran).toEqual([]);
  });

  it("stays open when the button is let go somewhere else", async () => {
    const { ran, getByText } = openPage();
    press(getByText("beta"), CONTROL);
    await nextTask();
    // The click lands on what holds both places.
    letGo(document.body, CONTROL);
    expect(rows()).toEqual(["Close beta"]);
    expect(ran).toEqual([]);
  });

  it("stays open when Control is let go before the button", async () => {
    const { ran, getByText } = openPage();
    press(getByText("beta"), CONTROL);
    await nextTask();
    letGo(getByText("beta"));
    expect(rows()).toEqual(["Close beta"]);
    expect(ran).toEqual([]);
  });

  it("is no double-click when it is done twice", async () => {
    const { ran, getByText } = openPage();
    await controlClick(getByText("beta"));
    await controlClick(getByText("beta"), 2);
    expect(rows()).toEqual(["Close beta"]);
    expect(ran).toEqual([]);
  });

  it("gives way to the menu of the next tab", async () => {
    const { ran, getByText } = openPage();
    await controlClick(getByText("beta"));
    await controlClick(getByText("alpha"));
    expect(rows()).toEqual(["Close alpha"]);
    expect(ran).toEqual([]);
  });

  it("closes on the next click elsewhere, which clicks what is there", async () => {
    const { ran, getByText } = openPage();
    await controlClick(getByText("beta"));
    press(getByText("alpha"));
    letGo(getByText("alpha"));
    expect(rows()).toEqual([]);
    expect(ran).toEqual(["alpha"]);
  });

  it("closes on a Control-click where no menu opens", async () => {
    const { ran, getByText } = openPage();
    await controlClick(getByText("beta"));
    await controlClick(getByText("New file"));
    expect(rows()).toEqual([]);
    expect(ran).toEqual(["New file"]);
  });

  it("runs the row that is clicked with Control still down", async () => {
    const { ran, getByText } = openPage();
    await controlClick(getByText("beta"));
    await controlClick(getByText("Close beta"));
    expect(rows()).toEqual([]);
    expect(ran).toEqual(["Close beta"]);
  });

  it("leaves the text it was opened on selected when the button is let go at once", () => {
    let field!: HTMLInputElement;
    render(() => (
      <>
        <input
          ref={field}
          value="hello wide world"
          onContextMenu={(e) => {
            e.preventDefault();
            showContextMenu(e.clientX, e.clientY, [{ label: "Cut", action: () => {} }]);
          }}
          // jsdom moves no caret for the mouse. The engines put it where selected
          // text was pressed, unless the release is cancelled.
          onMouseUp={(e) => {
            if (!e.defaultPrevented) field.setSelectionRange(5, 5);
          }}
        />
        <ContextMenu />
      </>
    ));
    const selected = () => [field.selectionStart, field.selectionEnd];
    field.focus();
    field.select();

    press(field, CONTROL);
    letGo(field, CONTROL);
    expect(rows()).toEqual(["Cut"]);
    expect(selected()).toEqual([0, 16]);

    press(field);
    letGo(field);
    expect(selected()).toEqual([5, 5]);
  });

  // A button that joins one already down sends no pointerdown, and a press whose
  // pointerdown was cancelled sends no mousedown.
  it.each(["mouseDown", "pointerDown"] as const)("knows a new press by its %s alone", (began) => {
    const { ran, getByText } = openPage();
    press(getByText("beta"), CONTROL);
    fireEvent[began](getByText("Close beta"));
    letGo(getByText("Close beta"));
    expect(ran).toEqual(["Close beta"]);
  });

  // Chromium ends the press in no click at all.
  it("leaves the keyboard its click when none came for the button", async () => {
    const { ran, getByText } = openPage();
    press(getByText("beta"), CONTROL);
    await nextTask();
    fireEvent.keyDown(document.querySelector(".context-menu")!, { key: "Escape" });
    fireEvent.click(getByText("New file"), { detail: 0 });
    expect(ran).toEqual(["New file"]);
  });
});

describe("ContextMenu over a dialog", () => {
  // As the app builds one: a click on what is behind it closes it, and a trap
  // holds the keyboard and answers Escape.
  function Dialog(props: { isOpen: boolean; onClose: () => void }) {
    let dialog: HTMLDivElement | undefined;
    createEffect(() => {
      if (!props.isOpen || !dialog) return;
      onCleanup(installFocusTrap(dialog, { onEscape: () => props.onClose() }));
    });
    return (
      <Show when={props.isOpen}>
        <div data-testid="behind" onClick={() => props.onClose()}>
          <div ref={dialog} role="dialog" aria-label="Settings" onClick={(e) => e.stopPropagation()}>
            <input type="text" aria-label="Search settings" />
            <button>Done</button>
          </div>
        </div>
      </Show>
    );
  }

  function openPage(options: { withDialog: boolean }) {
    const [isDialogOpen, setDialogOpen] = createSignal(options.withDialog);
    const page = render(() => (
      <>
        <button>To do</button>
        <Dialog isOpen={isDialogOpen()} onClose={() => setDialogOpen(false)} />
        <ContextMenu />
      </>
    ));
    return { ...page, isDialogOpen, setDialogOpen };
  }

  async function openMenuFrom(origin: HTMLElement) {
    origin.focus();
    showContextMenu(0, 0, [
      { label: "Paste", action: () => {} },
      { label: "Select all", action: () => {} },
    ]);
    await nextFrame();
    await nextTask();
  }

  const isMenuOpen = () => document.querySelector(".context-menu") !== null;

  it("has the keyboard while it is open, and the field it came from after that", async () => {
    const { getByLabelText, isDialogOpen } = openPage({ withDialog: true });
    const field = getByLabelText("Search settings");
    await openMenuFrom(field);
    expect(document.activeElement?.textContent).toBe("Paste");

    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect(isMenuOpen()).toBe(false);
    expect(isDialogOpen()).toBe(true);
    expect(document.activeElement).toBe(field);

    fireEvent.keyDown(field, { key: "Escape" });
    expect(isDialogOpen()).toBe(false);
  });

  it("closes alone on an Escape the field still hears", async () => {
    const { getByLabelText, isDialogOpen } = openPage({ withDialog: true });
    const field = getByLabelText("Search settings");
    await openMenuFrom(field);
    field.focus();
    fireEvent.keyDown(field, { key: "Escape" });
    expect(isMenuOpen()).toBe(false);
    expect(isDialogOpen()).toBe(true);
    expect(document.activeElement).toBe(field);
  });

  it("closes alone on a click beside the dialog", async () => {
    const { getByLabelText, getByTestId, isDialogOpen } = openPage({ withDialog: true });
    const field = getByLabelText("Search settings");
    await openMenuFrom(field);

    fireEvent.click(getByTestId("behind"));
    expect(isMenuOpen()).toBe(false);
    expect(isDialogOpen()).toBe(true);
    expect(document.activeElement).toBe(field);

    fireEvent.click(getByTestId("behind"));
    expect(isDialogOpen()).toBe(false);
  });

  it("closes on a click in the dialog, which clicks what is there", async () => {
    const { getByLabelText, getByText } = openPage({ withDialog: true });
    await openMenuFrom(getByLabelText("Search settings"));
    const clicked = vi.fn();
    getByText("Done").addEventListener("click", clicked);

    fireEvent.click(getByText("Done"));
    expect(isMenuOpen()).toBe(false);
    expect(clicked).toHaveBeenCalledTimes(1);
  });

  it("closes when a dialog opens over it, and the dialog has the keyboard", async () => {
    const { getByText, getByLabelText, setDialogOpen } = openPage({ withDialog: false });
    await openMenuFrom(getByText("To do"));
    setDialogOpen(true);
    expect(isMenuOpen()).toBe(false);
    expect(document.activeElement).toBe(getByLabelText("Search settings"));
  });

  it("closes with the dialog it was opened in", async () => {
    const { getByLabelText, setDialogOpen } = openPage({ withDialog: true });
    await openMenuFrom(getByLabelText("Search settings"));
    setDialogOpen(false);
    expect(isMenuOpen()).toBe(false);
  });
});
