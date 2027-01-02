import { afterEach, describe, expect, it } from "vitest";
import { cleanup, render } from "@solidjs/testing-library";
import StatusIcon, { type StatusTone } from "../../components/Icon/StatusIcon";
import ToastContainer from "../../components/Notifications/Toast";
import { dismissToast, showToast, type ToastType } from "../../stores/global/notifications";

const TONES: StatusTone[] = ["question", "info", "success", "warning", "error"];
const shown = (root: ParentNode) => root.querySelector(".status-icon use")?.getAttribute("href") ?? null;

afterEach(() => cleanup());

describe("StatusIcon", () => {
  it("gives every tone a shape of its own", () => {
    const shapes = TONES.map((tone) => {
      const { container, unmount } = render(() => <StatusIcon tone={tone} />);
      const shape = shown(container);
      unmount();
      return shape;
    });
    expect(shapes).not.toContain(null);
    expect(new Set(shapes).size).toBe(TONES.length);
  });

  it("stays out of what a screen reader says, which is the message itself", () => {
    const { container } = render(() => <StatusIcon tone="error" />);
    expect(container.querySelector(".status-icon")!.getAttribute("aria-hidden")).toBe("true");
  });
});

describe("a toast's kind", () => {
  const raised: number[] = [];
  afterEach(() => {
    while (raised.length) dismissToast(raised.pop()!);
  });

  it("is shown by the icon that leads its text", () => {
    const kinds: ToastType[] = ["info", "success", "warning", "error"];
    const { container } = render(() => <ToastContainer />);
    for (const kind of kinds) raised.push(showToast(`A ${kind} message`, kind, 0));
    const toasts = [...container.querySelectorAll(".toast")];
    expect(toasts.length).toBe(kinds.length);
    toasts.forEach((toast, i) => {
      expect(toast.firstElementChild!.classList.contains(`status-icon-${kinds[i]}`)).toBe(true);
    });
  });
});
