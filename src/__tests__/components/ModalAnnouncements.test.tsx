import { describe, it, expect, afterEach, beforeEach, vi } from "vitest";
import { render, cleanup } from "@solidjs/testing-library";
import { readdirSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import type { UpdatePhase } from "../../types/update";

// The toast column and the update banner are where the window announces things
// whatever is open over it. The focus trap sets the rest of the page aside and
// leaves those two live, so no dialog needs a live region of its own.

const fixtures = await vi.hoisted(async () => {
  const { createSignal } = await import("solid-js");
  const [phase, setPhase] = createSignal<UpdatePhase>({ status: "idle" });
  return { phase, setPhase };
});

vi.mock("../../stores/global/update", () => ({
  updateStore: {
    phase: fixtures.phase,
    dismiss: vi.fn(),
    install: vi.fn(),
    restart: vi.fn(),
    checkForUpdate: vi.fn(),
    openReleaseNotes: vi.fn(),
  },
}));
vi.mock("../../components/WindowProvider/WindowProvider", () => ({
  useWindow: () => ({ editor: { focusEditor: vi.fn() } }),
}));
vi.mock("../../stores/global/notes", () => ({ notesStore: { root: () => null } }));

import ConfirmDialog from "../../components/ConfirmDialog/ConfirmDialog";
import LinkAmbiguityPicker, {
  hideLinkPicker,
  showLinkCandidates,
} from "../../components/Editor/LinkAmbiguityPicker";
import ToastContainer from "../../components/Notifications/Toast";
import UpdateBanner from "../../components/UpdateBanner/UpdateBanner";
import { requestConfirm, settleConfirm } from "../../stores/global/dialogs";
import { dismissToast, showToast, toasts } from "../../stores/global/notifications";

/** What a screen reader reaches: nothing set aside, and nothing outside an
 * element that says it is the whole page. */
function isReachable(el: Element): boolean {
  if (el.closest("[inert], [aria-hidden='true']") !== null) return false;
  const claims = document.querySelector("[aria-modal='true']");
  return claims === null || claims.contains(el);
}

const frame = () => new Promise<void>((done) => requestAnimationFrame(() => done()));

function supportInert(): void {
  Object.defineProperty(HTMLElement.prototype, "inert", {
    value: false,
    writable: true,
    configurable: true,
  });
}

const MODALS = [
  {
    name: "a confirmation",
    dialog: ".confirm-dialog",
    open: () => void requestConfirm({ title: "Delete?", message: "Cannot undo." }),
    close: () => settleConfirm("dismissed"),
  },
  {
    name: "the link picker",
    dialog: ".link-picker",
    open: () => showLinkCandidates("Plan", ["/a/Plan.md", "/b/Plan.md"], () => {}),
    close: () => hideLinkPicker(),
  },
];

const ENGINES = [
  { name: "an engine with inert", setUp: supportInert },
  { name: "an engine without inert", setUp: () => {} },
];

beforeEach(() => {
  for (const toast of toasts()) dismissToast(toast.id);
});

afterEach(() => {
  settleConfirm("dismissed");
  hideLinkPicker();
  fixtures.setPhase({ status: "idle" });
  cleanup();
  delete (HTMLElement.prototype as unknown as Record<string, unknown>).inert;
});

describe("what is announced while a modal is open", () => {
  for (const engine of ENGINES) {
    for (const modal of MODALS) {
      it(`reaches the reader over ${modal.name}, in ${engine.name}`, async () => {
        engine.setUp();
        const { container } = render(() => (
          <>
            <div class="app-container">
              <button type="button" class="page">
                page
              </button>
              <ConfirmDialog />
              <LinkAmbiguityPicker />
            </div>
            <ToastContainer />
            <UpdateBanner />
          </>
        ));
        const page = container.querySelector<HTMLButtonElement>(".page")!;
        page.focus();

        modal.open();
        await frame();
        const dialog = container.querySelector(modal.dialog)!;
        const held = document.activeElement;
        expect(dialog.contains(held)).toBe(true);
        expect(isReachable(dialog)).toBe(true);
        expect(isReachable(page)).toBe(false);

        showToast("Could not save the theme", "error");
        fixtures.setPhase({ status: "checking" });
        const toast = container.querySelector(".toast")!;
        expect(toast.getAttribute("role")).toBe("alert");
        expect(isReachable(toast)).toBe(true);
        expect(isReachable(container.querySelector(".update-banner")!)).toBe(true);
        expect(document.activeElement).toBe(held);

        modal.close();
        expect(container.querySelector(modal.dialog)).toBeNull();
        expect(isReachable(page)).toBe(true);
        expect(container.querySelector(".app-container [inert], .app-container [aria-hidden]")).toBeNull();
        expect(document.activeElement).toBe(page);
      });
    }
  }

  // WebKit hides everything outside an element with aria-modal, the two live
  // surfaces with it.
  it("is never silenced by a dialog that claims the whole page", () => {
    const sources = (dir: string): string[] =>
      readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
        const full = join(dir, entry.name);
        if (entry.isDirectory()) return entry.name === "__tests__" ? [] : sources(full);
        return entry.name.endsWith(".tsx") ? [full] : [];
      });
    const claims = sources(resolve(process.cwd(), "src/components")).filter((file) =>
      /aria-modal/.test(readFileSync(file, "utf8")),
    );
    expect(claims).toEqual([]);
  });
});
