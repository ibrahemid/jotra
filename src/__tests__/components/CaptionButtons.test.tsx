import { describe, it, expect, afterEach, beforeEach, vi } from "vitest";
import { render, cleanup, fireEvent, waitFor } from "@solidjs/testing-library";

const h = vi.hoisted(() => ({
  chord: "",
  taken: false,
  unsupported: false,
  reportCaptionButtonMetrics: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("../../stores/global/hotkey", () => ({
  SHIPPED_WINDOW_CHORD: "CmdOrCtrl+Shift+Space",
  SHIPPED_CAPTURE_CHORD: "CmdOrCtrl+Shift+Alt+Space",
  hotkeyStore: {
    chord: () => h.chord,
    isTaken: () => h.taken,
    isUnsupported: () => h.unsupported,
  },
}));
vi.mock("../../services/tauri", () => ({
  reportCaptionButtonMetrics: h.reportCaptionButtonMetrics,
}));
vi.mock("../../services/events", () => ({ onEvent: vi.fn(async () => () => {}) }));

import CaptionButtons from "../../components/TitleBar/CaptionButtons";
import { formatKeybinding } from "../../lib/keybinding-format";

beforeEach(() => {
  h.chord = "CmdOrCtrl+Shift+Space";
  h.taken = false;
  h.unsupported = false;
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  cleanup();
});

// jsdom matches `:focus-visible` exactly like `:focus`, keyboard or pointer, so
// a keyboard focus is stated rather than performed.
function focusByKeyboard(target: HTMLElement) {
  const real = Element.prototype.matches;
  vi.spyOn(Element.prototype, "matches").mockImplementation(function (this: Element, selector: string) {
    return selector === ":focus-visible" ? true : real.call(this, selector);
  });
  fireEvent.focusIn(target);
}

async function hint(kind: "win" | "linux-close"): Promise<string | null | undefined> {
  const { container } = render(() => <CaptionButtons kind={kind} maximized={false} />);
  focusByKeyboard(container.querySelector<HTMLButtonElement>("button[aria-label='Hide']")!);
  return waitFor(() => {
    const tip = document.querySelector("[role='tooltip']");
    expect(tip).not.toBeNull();
    return tip!.textContent;
  });
}

describe("the caption's hide button", () => {
  for (const kind of ["win", "linux-close"] as const) {
    it(`says on ${kind} that Jotra keeps running and which chord brings it back`, async () => {
      expect(await hint(kind)).toBe(
        `Jotra keeps running. ${formatKeybinding("CmdOrCtrl+Shift+Space")} brings it back.`,
      );
    });
  }

  it("names no chord another app holds", async () => {
    h.taken = true;
    expect(await hint("win")).toBe("Jotra keeps running in the background.");
  });

  it("names no chord the session cannot deliver", async () => {
    h.unsupported = true;
    expect(await hint("linux-close")).toBe("Jotra keeps running in the background.");
  });
});

describe("the Windows maximize button", () => {
  class MeasuredObserver {
    constructor(private readonly run: ResizeObserverCallback) {}
    observe(target: Element) {
      target.getBoundingClientRect = () => new DOMRect(900, 0, 46, 32);
      this.run([], this as unknown as ResizeObserver);
    }
    unobserve() {}
    disconnect() {}
  }

  const Caption = () => <CaptionButtons kind="win" maximized={false} />;

  // The setup screen draws its own caption over the title bar's. Each report
  // comes with a listener that toggles the window, and two would undo each other.
  it("is reported to Windows once however many captions the window draws", async () => {
    h.reportCaptionButtonMetrics.mockClear();
    vi.stubGlobal("ResizeObserver", MeasuredObserver);
    render(() => (
      <>
        <Caption />
        <Caption />
      </>
    ));
    expect(h.reportCaptionButtonMetrics).toHaveBeenCalledTimes(1);

    cleanup();
    render(() => <Caption />);
    expect(h.reportCaptionButtonMetrics).toHaveBeenCalledTimes(2);
  });
});
