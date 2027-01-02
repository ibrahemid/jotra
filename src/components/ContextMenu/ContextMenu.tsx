import { createSignal, createEffect, on, onMount, Show, For, onCleanup } from "solid-js";
import Icon, { type IconName } from "../Icon/Icon";
import { setContextMenuOpen } from "../../lib/context-menu-open";
import { isModalOpen, modalOpenCount } from "../../lib/modal-stack";
import "./ContextMenu.css";
import "../SaveMarker/SaveMarker.css";

export interface MenuItem {
  label: string;
  action: () => void;
  danger?: boolean;
  /** Leading glyph. Omit it and the row is text only. */
  icon?: IconName;
  /**
   * Draws a divider *above* this item. Purely presentational: the item is still
   * a normal, clickable entry. It is not "this row is a separator" — reading it
   * that way silently killed every item that opened a group (Spelling settings,
   * Close all tabs, Clear all history).
   */
  separator?: boolean;
  /**
   * Names the group this item opens, drawn above it (below a `separator`).
   * Presentational like `separator`: the item stays an ordinary row and the
   * heading is never focused.
   */
  heading?: string;
  /** The only flag that makes an item non-actionable. */
  disabled?: boolean;
  /** Shortcut hint, right-aligned. */
  kbd?: string;
  /**
   * An on/off choice: the row is a checkbox item, drawn with a check when on.
   * Omit it for an ordinary action.
   */
  checked?: boolean;
  /**
   * A sentence of explanation rather than an action: it wraps, and the
   * keyboard passes over it like a disabled row.
   */
  note?: boolean;
  /** The save marker a tab carries, drawn after the label. */
  marker?: "unsaved" | "failed";
}

// A menu is positioned either at cursor coordinates (right-click) or anchored
// to an element's rect (a status-bar chip, or a word in the editor). Both modes
// share the same keyboard navigation and dismissal.
interface ContextMenuState {
  items: MenuItem[];
  cursor?: { x: number; y: number };
  anchor?: DOMRect;
  /**
   * The control that owns this menu, which is only ever the one an anchored
   * menu was opened from. A cursor menu has none: the element under the focus
   * when the user right-clicked did not open it.
   */
  trigger?: HTMLElement | null;
  /** Where the focus goes when the menu closes, in either mode. */
  restoreTo?: HTMLElement | null;
  /** Region the menu must stay inside. Defaults to the viewport. */
  bounds?: DOMRect;
  keepFocus?: boolean;
}

export interface AnchoredMenuOptions {
  keepFocus?: boolean;
}

const MODIFIER_KEYS = new Set(["Meta", "Control", "Alt", "Shift", "CapsLock"]);

// Singleton state — Jotra is single-window, single-instance per component
const [menu, setMenuState] = createSignal<ContextMenuState | null>(null);

function setMenu(next: ContextMenuState | null): void {
  setMenuState(next);
  setContextMenuOpen(next !== null);
}

/**
 * Opens the menu at the cursor. The element the user was on is captured here
 * rather than passed in, so every right-click — a tree row, a closed note, a
 * word in the editor — lands back where it started on Escape.
 */
export function showContextMenu(
  x: number,
  y: number,
  items: MenuItem[],
  bounds?: DOMRect,
) {
  setMenu({ items, cursor: { x, y }, restoreTo: focusedElement(), bounds });
}

/** Where the person is, or where the menu this one opens over came from. */
function focusedElement(): HTMLElement | null {
  const active = document.activeElement;
  if (active instanceof HTMLElement && active !== document.body && !active.closest(".context-menu")) {
    return active;
  }
  return menu()?.restoreTo ?? null;
}

/**
 * Opens the menu against `anchor`, preferring above it and flipping below when
 * there is not room. When `trigger` is given, focus returns to it on close, so
 * keyboard users land back where they started.
 *
 * `bounds` confines the menu to a region — the editor's scroller, say — so a
 * word near the top of the document does not open a menu over the tab bar.
 */
export function showAnchoredMenu(
  anchor: DOMRect,
  items: MenuItem[],
  trigger?: HTMLElement,
  bounds?: DOMRect,
  options: AnchoredMenuOptions = {},
) {
  const keepFocus = options.keepFocus === true;
  setMenu({
    items,
    anchor,
    trigger: trigger ?? null,
    restoreTo: keepFocus ? focusedElement() : trigger ?? null,
    bounds,
    keepFocus,
  });
}

export function hideContextMenu() {
  setMenu(null);
}

/**
 * Whether the open menu is the one `trigger` opened, so a trigger can say
 * `aria-expanded` from the menu's own state. Read in a component, it tracks:
 * every open and every dismiss goes through the same signal.
 */
export function isMenuOpenFor(trigger: HTMLElement | undefined): boolean {
  return trigger !== undefined && menu()?.trigger === trigger;
}

/** Keeps the menu off the very edge of its allowed region. */
const EDGE_GAP = 4;
/** Space between the menu and the thing it is anchored to. */
const GAP = 4;

function clamp(value: number, min: number, max: number): number {
  return Math.max(min, Math.min(value, max));
}

function noteId(index: number): string {
  return `context-menu-note-${index}`;
}

/**
 * The ids of a menu's explanation rows. They take no focus, so whatever takes
 * it when the menu opens is described by them.
 */
function noteIds(items: MenuItem[]): string | undefined {
  return items.flatMap((item, i) => (item.note ? [noteId(i)] : [])).join(" ") || undefined;
}

export default function ContextMenu() {
  // The one selected row: the keyboard, the pointer and Enter all go by it.
  const [focused, setFocused] = createSignal(-1);
  // Measured after render, so clamping uses the real box rather than a guess.
  const [size, setSize] = createSignal({ width: 0, height: 0 });
  let menuRef: HTMLDivElement | undefined;
  let buttons: (HTMLButtonElement | undefined)[] = [];
  /** What moved the selection last, once anything has. */
  let ledBy: "keys" | "pointer" | null = null;
  let pointerAt: { x: number; y: number } | null = null;
  /** Whether no press has begun since the menu last opened. */
  let isPressSpent = false;

  function handleClickOutside() {
    close();
  }

  function handlePress() {
    isPressSpent = false;
  }

  // Once the button comes up, the engines put the caret where selected text was
  // pressed. The menu that press opened is for that text, so it stays selected.
  function handleRelease(event: MouseEvent) {
    if (isPressSpent) event.preventDefault();
  }

  // On a Mac, Control with the main button opens a menu, and WebKit ends that
  // press in a click all the same. A click with no detail is the keyboard's.
  function isSpentClick(event: MouseEvent): boolean {
    return isPressSpent && event.detail !== 0;
  }

  // A dialog sits inside what is behind it, and a click there closes the dialog.
  // With a menu over the dialog that click is the menu's.
  function isBehindDialog(target: EventTarget | null): boolean {
    const origin = menu()?.restoreTo ?? null;
    return isModalOpen() && origin !== null && target instanceof Node && target.contains(origin);
  }

  // Heard before anything on the page hears it: a click that is the menu's goes
  // no further.
  function handleDocumentClick(event: MouseEvent) {
    const isSpent = isSpentClick(event);
    if (!isSpent && !isBehindDialog(event.target)) return;
    event.preventDefault();
    event.stopPropagation();
    if (!isSpent) close();
  }

  function close() {
    const restoreTo = menu()?.restoreTo;
    const restores = focusIsInMenuOrNowhere();
    setMenu(null);
    setFocused(-1);
    buttons = [];
    if (restores) restoreTo?.focus();
  }

  function focusIsInMenuOrNowhere(): boolean {
    const active = document.activeElement;
    if (active === null || active === document.body) return true;
    return menuRef !== undefined && menuRef.contains(active);
  }

  function edgeIndex(items: MenuItem[], last: boolean): number {
    const order = focusableIndices(items);
    return (last ? order[order.length - 1] : order[0]) ?? -1;
  }

  function focusableIndices(items: MenuItem[]): number[] {
    return items.map((it, i) => (it.disabled || it.note ? -1 : i)).filter((i) => i >= 0);
  }

  function moveFocus(delta: number) {
    const m = menu();
    if (!m) return;
    const order = focusableIndices(m.items);
    if (order.length === 0) return;
    const current = order.indexOf(focused());
    const next = current === -1 ? 0 : (current + delta + order.length) % order.length;
    selectByKey(order[next]);
  }

  function selectByKey(index: number) {
    ledBy = "keys";
    setFocused(index);
  }

  function selectByPointer(index: number) {
    const m = menu();
    const item = m?.items[index];
    if (!m || !item || item.disabled || item.note) return;
    // The field a `keepFocus` menu opened over keeps the keyboard until an
    // arrow key moves it into the menu.
    if (m.keepFocus && focused() < 0) return;
    ledBy = "pointer";
    setFocused(index);
  }

  // WebKit reports a move for a pointer at rest when the arrow keys scroll rows
  // under it. That pointer takes no selection back.
  function handlePointerMove(event: PointerEvent, index: number) {
    const was = pointerAt;
    pointerAt = { x: event.clientX, y: event.clientY };
    const moved = was !== null && (was.x !== event.clientX || was.y !== event.clientY);
    if (moved || ledBy !== "keys") selectByPointer(index);
  }

  // A wheel brings rows under a pointer at rest, and Chromium reports that as
  // an enter without a move.
  function handlePointerEnter(index: number) {
    if (ledBy === "pointer") selectByPointer(index);
  }

  // The menu closes before the row runs, never after. Closing restores the
  // focus to the trigger, so a row that opens a layer of its own would have the
  // focus pulled straight back out of it and the new layer would be left with
  // no keyboard exit. `Palette.tsx`'s handleSelect takes the same order.
  function activate(index: number) {
    const m = menu();
    const item = m?.items[index];
    if (!item || item.disabled || item.note) return;
    close();
    item.action();
  }

  function onKeyDown(event: KeyboardEvent) {
    switch (event.key) {
      case "ArrowDown":
        event.preventDefault();
        moveFocus(1);
        break;
      case "ArrowUp":
        event.preventDefault();
        moveFocus(-1);
        break;
      case "Home":
        event.preventDefault();
        selectByKey(edgeIndex(menu()?.items ?? [], false));
        break;
      case "End":
        event.preventDefault();
        selectByKey(edgeIndex(menu()?.items ?? [], true));
        break;
      case "Enter":
      case " ":
        event.preventDefault();
        if (focused() >= 0) activate(focused());
        break;
      case "Escape":
        event.preventDefault();
        close();
        break;
      case "Tab":
        close();
        break;
    }
  }

  // Focus the first actionable item when the menu opens, so arrow keys work at once.
  createEffect(() => {
    const m = menu();
    if (!m) return;
    ledBy = null;
    pointerAt = null;
    isPressSpent = true;
    setFocused(m.keepFocus ? -1 : edgeIndex(m.items, false));
  });

  // Measure once per open. The first paint may overflow the viewport by up to
  // one frame; re-reading the box then re-positions it.
  createEffect(() => {
    if (!menu()) {
      setSize({ width: 0, height: 0 });
      return;
    }
    const el = menuRef;
    if (!el) return;
    const rect = el.getBoundingClientRect();
    setSize((prev) =>
      prev.width === rect.width && prev.height === rect.height
        ? prev
        : { width: rect.width, height: rect.height },
    );
  });

  // Move DOM focus to follow the selected row, or to the menu itself when no
  // row is an action. A row the pointer is on stays where the pointer is.
  createEffect(() => {
    const m = menu();
    if (!m) return;
    const index = focused();
    if (index < 0 && (m.keepFocus || edgeIndex(m.items, false) >= 0)) return;
    const frame = requestAnimationFrame(() => {
      const target = index < 0 ? menuRef : buttons[index];
      target?.focus({ preventScroll: ledBy === "pointer" });
    });
    onCleanup(() => cancelAnimationFrame(frame));
  });

  // Register the outside-click dismisser only while the menu is open, and only
  // after the opening event has finished propagating. Solid delegates clicks at
  // the document, so a chip's onClick opens the menu during the same click that
  // a document-level listener would then read as "outside" and close instantly.
  // Deferring registration past the current event loop tick lets the opening
  // click complete first; the next click (a genuine outside click) dismisses.
  createEffect(() => {
    if (!menu()) return;
    let registered = false;
    const timer = setTimeout(() => {
      document.addEventListener("click", handleClickOutside);
      registered = true;
    }, 0);
    onCleanup(() => {
      clearTimeout(timer);
      if (registered) document.removeEventListener("click", handleClickOutside);
    });
  });

  // A button that joins one already down sends no pointerdown, and a press whose
  // pointerdown was cancelled sends no mousedown.
  onMount(() => {
    const presses = ["pointerdown", "mousedown"] as const;
    const clicks = ["click", "dblclick"] as const;
    for (const type of presses) document.addEventListener(type, handlePress, true);
    document.addEventListener("mouseup", handleRelease, true);
    for (const type of clicks) document.addEventListener(type, handleDocumentClick, true);
    onCleanup(() => {
      for (const type of presses) document.removeEventListener(type, handlePress, true);
      document.removeEventListener("mouseup", handleRelease, true);
      for (const type of clicks) document.removeEventListener(type, handleDocumentClick, true);
    });
  });

  // A dialog that opens covers what the menu is for, and one that closes takes it
  // away.
  createEffect(
    on(
      modalOpenCount,
      () => {
        if (menu()) close();
      },
      { defer: true },
    ),
  );

  // Keys that reach the document while focus is outside the menu: a menu
  // opened from a focused element can lose focus, and a `keepFocus` menu never
  // takes it. Escape closes the menu and goes no further. In a `keepFocus` menu
  // a bare modifier leaves it open, ArrowDown/ArrowUp move focus to its
  // first/last row, and any other key closes it and goes on to the focused
  // element. Any other menu closes on a printable key, Backspace or Enter and
  // lets the key through.
  function handleDocumentKeyDown(event: KeyboardEvent) {
    if (menuRef && event.target instanceof Node && menuRef.contains(event.target)) return;
    const m = menu();
    if (!m) return;
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      close();
      return;
    }
    if (!m.keepFocus) {
      if (event.key.length === 1 || event.key === "Backspace" || event.key === "Enter") close();
      return;
    }
    if (MODIFIER_KEYS.has(event.key)) return;
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      const index = edgeIndex(m.items, event.key === "ArrowUp");
      if (index >= 0) {
        event.preventDefault();
        event.stopPropagation();
        selectByKey(index);
        return;
      }
    }
    close();
  }

  createEffect(() => {
    if (!menu()) return;
    document.addEventListener("keydown", handleDocumentKeyDown, true);
    onCleanup(() => document.removeEventListener("keydown", handleDocumentKeyDown, true));
  });

  /** The region the menu may occupy: the caller's bounds, else the viewport. */
  function limits(m: ContextMenuState) {
    return {
      top: (m.bounds?.top ?? 0) + EDGE_GAP,
      bottom: (m.bounds?.bottom ?? window.innerHeight) - EDGE_GAP,
      left: (m.bounds?.left ?? 0) + EDGE_GAP,
      right: (m.bounds?.right ?? window.innerWidth) - EDGE_GAP,
    };
  }

  function positionStyle(m: ContextMenuState): Record<string, string> {
    const box = limits(m);
    const height = size().height;

    if (m.anchor) {
      // Prefer above (the status-bar chips sit at the bottom of the window), but
      // flip below when there is no room — a misspelled word on the first line
      // would otherwise open its corrections over the tab bar.
      const fitsAbove = m.anchor.top - GAP - height >= box.top;
      const top = fitsAbove ? m.anchor.top - GAP - height : m.anchor.bottom + GAP;
      return {
        left: `${clampLeft(clamp(m.anchor.left, box.left, box.right - size().width), m)}px`,
        top: `${clamp(top, box.top, Math.max(box.top, box.bottom - height))}px`,
      };
    }

    // Cursor mode: flip back over the cursor when the menu would overflow, so a
    // right-click near the right or bottom edge stays fully on screen.
    const x = m.cursor?.x ?? 0;
    const y = m.cursor?.y ?? 0;
    const width = size().width;
    const left = x + width > box.right ? x - width : x;
    const top = y + height > box.bottom ? y - height : y;
    return {
      left: `${clampLeft(left, m)}px`,
      top: `${clamp(top, box.top, Math.max(box.top, box.bottom - height))}px`,
    };
  }

  function clampLeft(left: number, m: ContextMenuState): number {
    const box = limits(m);
    return clamp(left, box.left, Math.max(box.left, box.right - size().width));
  }

  return (
    <Show when={menu()}>
      {(m) => (
        <div
          ref={(el) => (menuRef = el)}
          class="context-menu"
          classList={{ "has-selection": focused() >= 0 }}
          role="menu"
          tabindex={-1}
          aria-describedby={edgeIndex(m().items, false) < 0 ? noteIds(m().items) : undefined}
          data-jotra-focus-silent
          style={positionStyle(m())}
          onWheel={() => {
            ledBy = "pointer";
          }}
          onClick={(e) => e.stopPropagation()}
          onMouseDown={(e) => {
            // WebView2 and WebKitGTK focus a button on mousedown.
            if (m().keepFocus) e.preventDefault();
          }}
          onKeyDown={onKeyDown}
        >
          <For each={m().items}>
            {(item, index) => (
              <>
                {item.separator && <div class="context-menu-separator" />}
                {item.heading && (
                  <div class="context-menu-heading" aria-hidden="true">
                    {item.heading}
                  </div>
                )}
                <button
                  ref={(el) => (buttons[index()] = el)}
                  type="button"
                  id={item.note ? noteId(index()) : undefined}
                  role={item.checked === undefined ? "menuitem" : "menuitemcheckbox"}
                  aria-checked={item.checked === undefined ? undefined : item.checked}
                  aria-describedby={
                    index() === edgeIndex(m().items, false) ? noteIds(m().items) : undefined
                  }
                  tabindex={-1}
                  data-jotra-focus-silent
                  disabled={item.disabled || item.note}
                  class={`context-menu-item ${item.danger ? "context-menu-danger" : ""}`}
                  classList={{
                    "context-menu-note": item.note === true,
                    "is-selected": focused() === index(),
                  }}
                  onClick={() => activate(index())}
                  onFocus={() => setFocused(index())}
                  onPointerEnter={() => handlePointerEnter(index())}
                  onPointerMove={(event) => handlePointerMove(event, index())}
                >
                  {item.checked === true && <Icon name="check" />}
                  {item.checked === false && <span class="context-menu-check-space" aria-hidden="true" />}
                  {item.icon && <Icon name={item.icon} />}
                  <span class="context-menu-label">{item.label}</span>
                  {item.marker && (
                    <span
                      class="save-marker"
                      classList={{ "save-marker--failed": item.marker === "failed" }}
                      role="img"
                      aria-label={item.marker === "failed" ? "Not saved" : "Unsaved changes"}
                    />
                  )}
                  {item.kbd && <span class="context-menu-kbd">{item.kbd}</span>}
                </button>
              </>
            )}
          </For>
        </div>
      )}
    </Show>
  );
}
