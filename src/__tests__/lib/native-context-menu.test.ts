import { describe, it, expect, afterEach, vi } from "vitest";

const mocks = vi.hoisted(() => ({
  showContextMenu: vi.fn(),
  readClipboardText: vi.fn().mockResolvedValue(""),
  writeClipboardText: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("../../components/ContextMenu/ContextMenu", () => ({
  showContextMenu: mocks.showContextMenu,
}));

vi.mock("../../services/tauri", () => ({
  readClipboardText: mocks.readClipboardText,
  writeClipboardText: mocks.writeClipboardText,
}));

import { installNativeContextMenuSuppressor } from "../../lib/native-context-menu";

let dispose: (() => void) | null = null;

afterEach(() => {
  dispose?.();
  dispose = null;
  document.body.innerHTML = "";
  mocks.showContextMenu.mockReset();
});

function rightClick(target: EventTarget): MouseEvent {
  const event = new MouseEvent("contextmenu", {
    bubbles: true,
    cancelable: true,
    clientX: 20,
    clientY: 30,
  });
  target.dispatchEvent(event);
  return event;
}

describe("native context menu suppression", () => {
  it("suppresses the engine menu on plain chrome and shows nothing", () => {
    dispose = installNativeContextMenuSuppressor();
    const div = document.createElement("div");
    document.body.append(div);

    const event = rightClick(div);
    expect(event.defaultPrevented).toBe(true);
    expect(mocks.showContextMenu).not.toHaveBeenCalled();
  });

  it("never stops propagation, so delegated menus still receive the event", () => {
    // Solid delegates `contextmenu` at the document: the tab bar and the three
    // sidebar menus all arrive through that one listener. Calling
    // stopPropagation here would kill every one of them.
    dispose = installNativeContextMenuSuppressor();
    const div = document.createElement("div");
    document.body.append(div);

    const seen = vi.fn();
    document.addEventListener("contextmenu", seen);
    try {
      rightClick(div);
      expect(seen).toHaveBeenCalledTimes(1);
    } finally {
      document.removeEventListener("contextmenu", seen);
    }
  });

  it("leaves a surface that already opened its own menu alone", () => {
    dispose = installNativeContextMenuSuppressor();
    const owner = document.createElement("div");
    document.body.append(owner);
    // What the editor extension and the tab bar do.
    owner.addEventListener("contextmenu", (e) => e.preventDefault());

    rightClick(owner);
    expect(mocks.showContextMenu).not.toHaveBeenCalled();
  });

  it("gives a text input its own menu", () => {
    dispose = installNativeContextMenuSuppressor();
    const input = document.createElement("input");
    input.type = "text";
    input.value = "hello world";
    document.body.append(input);
    input.setSelectionRange(0, 5);

    const event = rightClick(input);
    expect(event.defaultPrevented).toBe(true);
    expect(mocks.showContextMenu).toHaveBeenCalledTimes(1);

    const [x, y, items] = mocks.showContextMenu.mock.calls[0];
    expect([x, y]).toEqual([20, 30]);
    expect(items.map((i: { label: string }) => i.label)).toEqual([
      "Cut",
      "Copy",
      "Paste",
      "Select all",
    ]);
  });

  it("pastes and cuts as typing does, so undo and a field saved on leaving count it", async () => {
    // jsdom has no execCommand. This one types into the focused field as the
    // engines do.
    const typed: unknown[][] = [];
    const execCommand = (...args: unknown[]): boolean => {
      typed.push([...args, document.activeElement]);
      return true;
    };
    Object.assign(document, { execCommand });
    try {
      dispose = installNativeContextMenuSuppressor();
      mocks.readClipboardText.mockResolvedValueOnce("18");
      const size = document.createElement("input");
      size.type = "number";
      size.value = "14";
      document.body.append(size);
      // WebKit throws here for a number field.
      size.setRangeText = () => {
        throw new DOMException("no selection", "InvalidStateError");
      };
      rightClick(size);
      const pick = (label: string): void => {
        const items = mocks.showContextMenu.mock.lastCall?.[2] as {
          label: string;
          action: () => void;
        }[];
        items.find((item) => item.label === label)?.action();
      };
      pick("Paste");
      await vi.waitFor(() => expect(typed).toEqual([["insertText", false, "18", size]]));

      const name = document.createElement("input");
      name.type = "text";
      name.value = "hello world";
      document.body.append(name);
      name.setSelectionRange(0, 5);
      rightClick(name);
      pick("Cut");
      await vi.waitFor(() => expect(typed[1]).toEqual(["insertText", false, "", name]));
      expect(mocks.writeClipboardText).toHaveBeenLastCalledWith("hello");
    } finally {
      Reflect.deleteProperty(document, "execCommand");
    }
  });

  it("types nowhere else once the field is gone, and over the same words once their selection is", async () => {
    const execCommand = vi.fn(() => true);
    Object.assign(document, { execCommand });
    try {
      dispose = installNativeContextMenuSuppressor();
      const elsewhere = document.body.appendChild(document.createElement("textarea"));
      const field = document.body.appendChild(document.createElement("input"));
      field.type = "text";
      field.value = "hello wide world";
      field.setSelectionRange(6, 10);
      const open = () => {
        rightClick(field);
        return mocks.showContextMenu.mock.lastCall?.[2] as { label: string; action: () => void }[];
      };
      const paste = (items: { label: string; action: () => void }[]) =>
        items.find((item) => item.label === "Paste")?.action();

      mocks.readClipboardText.mockResolvedValue("new");
      const items = open();
      field.setSelectionRange(0, 0);
      paste(items);
      await vi.waitFor(() => expect(execCommand).toHaveBeenCalledTimes(1));
      expect([field.selectionStart, field.selectionEnd]).toEqual([6, 10]);

      const late = open();
      field.remove();
      elsewhere.focus();
      paste(late);
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(execCommand).toHaveBeenCalledTimes(1);
      expect(document.activeElement).toBe(elsewhere);
    } finally {
      mocks.readClipboardText.mockResolvedValue("");
      Reflect.deleteProperty(document, "execCommand");
    }
  });

  /** Picks Paste in a field, and has the clipboard answer after `meanwhile`. */
  async function pasteLate(field: HTMLInputElement, meanwhile: () => void): Promise<void> {
    let answer!: (text: string) => void;
    mocks.readClipboardText.mockReturnValueOnce(new Promise((resolve) => (answer = resolve)));
    rightClick(field);
    const items = mocks.showContextMenu.mock.lastCall?.[2] as { label: string; action: () => void }[];
    items.find((item) => item.label === "Paste")?.action();
    meanwhile();
    answer("new");
    await new Promise((resolve) => setTimeout(resolve, 0));
  }

  it("keeps what is typed before the clipboard answers", async () => {
    dispose = installNativeContextMenuSuppressor();
    const field = document.body.appendChild(document.createElement("input"));
    field.value = "hello wide world";
    field.setSelectionRange(6, 10);

    await pasteLate(field, () => field.setRangeText("narrow ", 6, 10, "end"));
    expect(field.value).toBe("hello narrow new world");
  });

  it("leaves the keyboard where it went before the clipboard answered", async () => {
    dispose = installNativeContextMenuSuppressor();
    const field = document.body.appendChild(document.createElement("input"));
    const elsewhere = document.body.appendChild(document.createElement("textarea"));

    await pasteLate(field, () => elsewhere.focus());
    expect(document.activeElement).toBe(elsewhere);
    expect(field.value).toBe("");
  });

  it("omits cut and copy in a field with no selection", () => {
    dispose = installNativeContextMenuSuppressor();
    const input = document.createElement("input");
    input.type = "text";
    input.value = "hello";
    document.body.append(input);
    input.setSelectionRange(2, 2);

    rightClick(input);
    const items = mocks.showContextMenu.mock.calls[0][2];
    expect(items.map((i: { label: string }) => i.label)).toEqual(["Paste", "Select all"]);
  });

  it("covers textareas too", () => {
    dispose = installNativeContextMenuSuppressor();
    const area = document.createElement("textarea");
    area.value = "text";
    document.body.append(area);

    rightClick(area);
    expect(mocks.showContextMenu).toHaveBeenCalledTimes(1);
  });

  it("ignores inputs with no text to act on", () => {
    dispose = installNativeContextMenuSuppressor();
    const checkbox = document.createElement("input");
    checkbox.type = "checkbox";
    document.body.append(checkbox);

    rightClick(checkbox);
    expect(mocks.showContextMenu).not.toHaveBeenCalled();
  });

  it("disables the editing verbs on a read-only field", () => {
    dispose = installNativeContextMenuSuppressor();
    const input = document.createElement("input");
    input.type = "text";
    input.value = "locked";
    input.readOnly = true;
    document.body.append(input);
    input.setSelectionRange(0, 6);

    rightClick(input);
    const items = mocks.showContextMenu.mock.calls[0][2];
    const byLabel = Object.fromEntries(items.map((i: { label: string }) => [i.label, i]));
    expect(byLabel["Cut"].disabled).toBe(true);
    expect(byLabel["Paste"].disabled).toBe(true);
    expect(byLabel["Copy"].disabled).toBeFalsy();
  });

  it("stops suppressing once disposed", () => {
    const stop = installNativeContextMenuSuppressor();
    stop();
    const div = document.createElement("div");
    document.body.append(div);

    expect(rightClick(div).defaultPrevented).toBe(false);
  });
});
