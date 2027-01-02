import { getFirstFocusable, getFocusableWithin } from "./focusable";
import { isImeComposing } from "./ime";
import { pushModal, popModal } from "./modal-stack";

export interface FocusTrapOptions {
  onEscape?: () => void;
  isActive?: () => boolean;
  fallbackRestore?: () => HTMLElement | null;
}

function isRestorable(el: Element | null): el is HTMLElement {
  if (!el) return false;
  if (!(el instanceof HTMLElement)) return false;
  if (!el.isConnected) return false;
  if (el === document.body) return false;
  return true;
}

const SILENT_ATTR = "data-jotra-focus-silent";

/**
 * Marks a surface a modal leaves live: the toast column and the update banner
 * report what happened inside the modal, and the setup screen's bar moves and
 * hides the window, so they stay clickable and announced.
 */
export const FOCUS_TRAP_EXEMPT = "data-jotra-focus-trap-exempt";

function matchesFocusVisible(el: Element | null): boolean {
  if (!el) return false;
  try {
    return el.matches(":focus-visible");
  } catch {
    // Engine cannot evaluate :focus-visible — never suppress a ring we cannot prove is unwanted.
    return true;
  }
}

function restoreFocusQuietly(el: HTMLElement): void {
  el.setAttribute(SILENT_ATTR, "");
  const controller = new AbortController();
  const clear = () => {
    el.removeAttribute(SILENT_ATTR);
    controller.abort();
  };
  el.addEventListener("keydown", clear, { signal: controller.signal });
  el.addEventListener("focusout", clear, { signal: controller.signal });
  el.focus();
}

/**
 * Sets the page behind `container` aside and answers what puts it back. A
 * dialog carries no `aria-modal` of its own: WebKit hides everything outside an
 * element that has it, the exempt surfaces too.
 */
function setPageAside(container: HTMLElement): () => void {
  // WebKit before 15.5 has no `inert`, and there the page is hidden from a
  // screen reader by name.
  const hidesByName = !("inert" in HTMLElement.prototype);
  const undo: (() => void)[] = [];
  let node: HTMLElement | null = container;
  while (node && node !== document.body) {
    const parent: HTMLElement | null = node.parentElement;
    if (!parent) break;
    for (const child of Array.from(parent.children)) {
      if (child === node) continue;
      if (!(child instanceof HTMLElement)) continue;
      if (child.hasAttribute("inert")) continue;
      if (child.hasAttribute(FOCUS_TRAP_EXEMPT)) continue;
      child.setAttribute("inert", "");
      undo.push(() => child.removeAttribute("inert"));
      if (hidesByName && !child.hasAttribute("aria-hidden")) {
        child.setAttribute("aria-hidden", "true");
        undo.push(() => child.removeAttribute("aria-hidden"));
      }
    }
    node = parent;
  }
  return () => {
    for (const step of undo) step();
  };
}

export function installFocusTrap(
  container: HTMLElement,
  opts: FocusTrapOptions = {},
): () => void {
  const previouslyFocused = document.activeElement;
  // Must be read before the trap moves focus — afterwards the origin reports focus-visible.
  // An origin still carrying the silent attribute was focused by a previous quiet restore,
  // so its focus-visible match is synthetic and must not promote this teardown to the loud path.
  const originWasFocusVisible =
    matchesFocusVisible(previouslyFocused) &&
    !(previouslyFocused instanceof Element && previouslyFocused.hasAttribute(SILENT_ATTR));
  const bringPageBack = setPageAside(container);
  pushModal();
  let popped = false;

  if (!container.contains(previouslyFocused)) {
    const first = getFirstFocusable(container);
    if (first) {
      first.focus();
    } else {
      if (!container.hasAttribute("tabindex")) container.setAttribute("tabindex", "-1");
      container.focus();
    }
  }

  // A click on a button does not focus it on macOS, so after any click inside
  // the dialog the active element is the body and a keydown never bubbles
  // through the container. The listener sits on the document and claims a key
  // that started inside the container or from nowhere (body), as long as this
  // trap is the live one (a stacked dialog inerts the ones beneath it).
  function ownsEvent(e: KeyboardEvent): boolean {
    if (container.closest("[inert]") !== null) return false;
    const target = e.target;
    if (!(target instanceof Node)) return true;
    if (container.contains(target)) return true;
    return target === document.body || target === document.documentElement;
  }

  function onKeyDown(e: KeyboardEvent) {
    if (opts.isActive && !opts.isActive()) return;
    if (!ownsEvent(e)) return;
    // An input method holds this key: Escape drops its candidate, Tab takes one.
    if (isImeComposing(e)) return;
    if (e.key === "Escape") {
      if (opts.onEscape) {
        e.preventDefault();
        e.stopPropagation();
        opts.onEscape();
      }
      return;
    }
    if (e.key !== "Tab") return;
    const list = getFocusableWithin(container);
    if (list.length === 0) {
      e.preventDefault();
      return;
    }
    const active = document.activeElement as HTMLElement | null;
    const idx = active ? list.indexOf(active) : -1;
    let nextIdx: number;
    if (e.shiftKey) {
      nextIdx = idx <= 0 ? list.length - 1 : idx - 1;
    } else {
      nextIdx = idx === -1 || idx === list.length - 1 ? 0 : idx + 1;
    }
    e.preventDefault();
    list[nextIdx].focus();
  }

  document.addEventListener("keydown", onKeyDown);

  return () => {
    document.removeEventListener("keydown", onKeyDown);
    bringPageBack();
    if (!popped) {
      popModal();
      popped = true;
    }
    if (isRestorable(previouslyFocused)) {
      if (originWasFocusVisible) previouslyFocused.focus();
      else restoreFocusQuietly(previouslyFocused);
    } else {
      const fallback = opts.fallbackRestore?.() ?? null;
      if (isRestorable(fallback)) fallback.focus();
    }
  };
}
