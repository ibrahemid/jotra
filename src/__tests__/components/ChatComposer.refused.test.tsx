import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, cleanup, fireEvent, waitFor } from "@solidjs/testing-library";

// A file the sizes call refuses, seen from the composer over the real store
// and the real send: the pick that brought it says why it is not on the row for
// as long as the message that lacks it is being written, and the chip of the
// tab in front says why it holds Send back.

const mocks = vi.hoisted(() => ({
  chatState: vi.fn(),
  chatNew: vi.fn(),
  chatSend: vi.fn(),
  chatOpen: vi.fn(),
  chatAttachedSizes: vi.fn(),
  requestConfirm: vi.fn(),
  showToast: vi.fn(),
  candidates: vi.fn(),
  folders: vi.fn(),
  notePathsInFolder: vi.fn(),
  activeTabs: vi.fn<() => { id: string; source_path: string | null; size_bytes: number }[]>(
    () => [],
  ),
}));

vi.mock("../../services/tauri", () => ({
  chatState: mocks.chatState,
  chatNew: mocks.chatNew,
  chatSend: mocks.chatSend,
  chatOpen: mocks.chatOpen,
  chatList: vi.fn().mockResolvedValue([]),
  chatRenderReply: vi.fn().mockResolvedValue(""),
  chatAttachedSizes: mocks.chatAttachedSizes,
}));

vi.mock("../../stores/global/dialogs", () => ({ requestConfirm: mocks.requestConfirm }));

vi.mock("../../stores/global/notifications", () => ({ showToast: mocks.showToast }));

vi.mock("../../components/SettingsModal/SettingsModal", () => ({
  default: () => null,
  openSettings: vi.fn(),
}));

vi.mock("../../stores/global/link", () => ({
  linkStore: {
    noteNameCandidates: mocks.candidates,
    noteFolderCandidates: mocks.folders,
    notePathsInFolder: mocks.notePathsInFolder,
  },
}));

vi.mock("../../stores/global/buffer-registry", () => ({
  bufferRegistry: { activeTabs: mocks.activeTabs },
}));

vi.mock("../../stores/global/window-registry", () => ({
  windowRegistry: { getActive: () => ({ tabs: { activeTabId: () => "t1" } }) },
}));

vi.mock("../../components/Chat/ChatConnectionControl", () => ({
  default: () => <button type="button">Connection</button>,
}));

import ChatComposer from "../../components/Chat/ChatComposer";
import { chatStore } from "../../stores/global/chat";

const BIG = "/notes/Ideas/Big.md";
const SMALL = "/notes/Small.md";
const TOO_LARGE = "Ideas/Big.md is too large to attach.";
const GONE = "This file is no longer there.";
const TOO_MANY = "Attach at most 20 files to one conversation.";

const READY = {
  enabled: true,
  provider: "ollama",
  model: "a-model",
  host: "localhost",
  host_port: "localhost:11434",
  is_hosted: false,
  is_private_network: false,
  is_allowed: true,
  is_consented: true,
  key_state: { is_set: true },
  sends_key: false,
  is_on_device: false,
};

/** What the sizes call finds on disk: a file's size, or the words it is
 * refused in. One refused file refuses the whole call, and so do more files
 * than one message carries. */
function disk(files: Record<string, number | string>, most = 20) {
  mocks.chatAttachedSizes.mockImplementation(async (paths: string[]) => {
    if (paths.length > most) throw TOO_MANY;
    return paths.map((path) => {
      const held = files[path];
      if (typeof held === "string") throw held;
      return { path, key: path.replace("/notes/", ""), bytes: held };
    });
  });
}

function mount() {
  return render(() => <ChatComposer openNote={() => "ready"} onClose={() => undefined} />);
}

function lines(container: HTMLElement): (string | null)[] {
  return Array.from(container.querySelectorAll(".chat-composer-note")).map((el) => el.textContent);
}

function field(container: HTMLElement): HTMLTextAreaElement {
  return container.querySelector(".chat-composer-input") as HTMLTextAreaElement;
}

function type(container: HTMLElement, text: string) {
  const el = field(container);
  el.value = text;
  el.setSelectionRange(text.length, text.length);
  fireEvent.input(el);
}

function press(container: HTMLElement, key: string) {
  fireEvent.keyDown(field(container), { key });
}

/** Types an `@` query and takes the first row it offers with Enter. */
async function pickFirst(container: HTMLElement, text = "read @Big") {
  type(container, text);
  await waitFor(() => expect(container.querySelector(".chat-mention-row")).not.toBeNull());
  press(container, "Enter");
}

/** Picks the file that is refused, and waits for the line that says so. */
async function pickRefused(container: HTMLElement) {
  await pickFirst(container);
  await waitFor(() => expect(lines(container)).toEqual([TOO_LARGE]));
}

function front(path: string) {
  return { id: "t1", note: { path, name: path.split("/").pop() ?? path, bytes: 9 } };
}

/** Opens a stored chat whose one turn is a person's. */
async function openChat() {
  mocks.chatOpen.mockResolvedValue({
    id: "c2",
    title: "A chat",
    created_at: "",
    updated_at: "",
    provider: "ollama",
    model: "a-model",
    turns: [{ role: "user", content: "what does it argue", attachments: [], proposals: [] }],
  });
  await chatStore.open("c2");
}

/** Lets an answer that is already in land. */
function settle() {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

beforeEach(() => {
  for (const mock of Object.values(mocks)) mock.mockReset();
  disk({ [BIG]: TOO_LARGE, [SMALL]: 9 });
  mocks.chatState.mockResolvedValue(READY);
  mocks.chatNew.mockResolvedValue({
    id: "c1",
    title: "New chat",
    created_at: "",
    updated_at: "",
    provider: "ollama",
    model: "a-model",
    turns: [],
  });
  mocks.chatSend.mockResolvedValue({ conversation_id: "c1", request_id: "r", attached: [] });
  mocks.requestConfirm.mockResolvedValue(false);
  mocks.candidates.mockImplementation(async (query: string) =>
    query === "Small"
      ? [{ path: SMALL, name: "Small.md", folder: "" }]
      : [{ path: BIG, name: "Big.md", folder: "Ideas" }],
  );
  mocks.folders.mockResolvedValue([]);
  mocks.notePathsInFolder.mockResolvedValue([]);
  mocks.activeTabs.mockReturnValue([{ id: "t1", source_path: BIG, size_bytes: 9 }]);
  chatStore.reset();
  for (const note of chatStore.attachments()) chatStore.detach(note.path);
});

afterEach(() => {
  cleanup();
});

describe("a file that cannot be attached", () => {
  it("is refused at the pick, with the reason and no chip", async () => {
    const { container } = mount();

    await pickRefused(container);

    expect(container.querySelector(".chat-chip")).toBeNull();
    expect(chatStore.draft()).toBe("read ");
  });

  it("is refused by Add open file, until a try that attaches it", async () => {
    const { container, getByRole } = mount();
    const add = getByRole("button", { name: "Add open file" });

    fireEvent.click(add);

    await waitFor(() => expect(lines(container)).toEqual([TOO_LARGE]));
    expect(container.querySelector(".chat-chip")).toBeNull();

    disk({ [BIG]: 9 });
    fireEvent.click(add);

    await waitFor(() => expect(container.querySelectorAll(".chat-chip")).toHaveLength(1));
    expect(lines(container)).toEqual([]);
  });

  it("holds Send back from the tab in front, named once", async () => {
    chatStore.setDraft("what does it argue");
    await chatStore.followTab(front(BIG));
    const { container, getByRole } = mount();

    expect(container.querySelector(".chat-chip.is-auto.is-unreadable")).not.toBeNull();
    expect(lines(container)).toEqual([TOO_LARGE]);
    expect((getByRole("button", { name: "Send" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("is named where the reason does not name it", async () => {
    disk({ [BIG]: GONE });
    await chatStore.followTab(front(BIG));
    const { container } = mount();

    expect(lines(container)).toEqual([`${BIG}: ${GONE}`]);
  });

  it("is named by its whole path beside a chip of the same name", async () => {
    await chatStore.followTab(front(BIG));
    chatStore.attach({ path: "/elsewhere/Big.md", name: "Big.md", bytes: 9 });
    const { container } = mount();

    expect(lines(container)).toEqual([`${BIG}: ${TOO_LARGE}`]);
  });

  it("is said once however often the row is read again", async () => {
    await chatStore.followTab(front(BIG));
    const { container } = mount();
    const said = container.querySelector(".chat-composer-note");

    await chatStore.refreshAttachedSizes();

    expect(lines(container)).toEqual([TOO_LARGE]);
    expect(container.querySelector(".chat-composer-note")).toBe(said);
  });
});

describe("the message a refused pick is missing from", () => {
  it("says so while it is written, and no longer once it is sent", async () => {
    const { container } = mount();
    await pickRefused(container);

    type(container, "read i");
    type(container, "read it");
    expect(lines(container)).toEqual([TOO_LARGE]);

    press(container, "Enter");

    await waitFor(() => expect(mocks.chatSend).toHaveBeenCalledTimes(1));
    expect(mocks.chatSend.mock.calls[0].slice(1, 3)).toEqual(["read it", []]);
    await waitFor(() => expect(lines(container)).toEqual([]));
  });

  it("says so for a folder as for a file", async () => {
    mocks.folders.mockResolvedValue([{ folder: "Ideas", notes: 1 }]);
    mocks.notePathsInFolder.mockResolvedValue([BIG]);
    const { container } = mount();
    await pickFirst(container, "read @Ideas/");
    await waitFor(() => expect(lines(container)).toEqual([TOO_LARGE]));

    type(container, "read them");
    expect(lines(container)).toEqual([TOO_LARGE]);

    press(container, "Enter");

    await waitFor(() => expect(lines(container)).toEqual([]));
  });

  it("still says so when Send is stopped", async () => {
    mocks.chatState.mockResolvedValue({ ...READY, model: "" });
    const { container } = mount();
    await pickRefused(container);
    type(container, "read it");

    press(container, "Enter");

    await waitFor(() => expect(mocks.requestConfirm).toHaveBeenCalledTimes(1));
    await settle();
    expect(mocks.chatSend).not.toHaveBeenCalled();
    expect(chatStore.draft()).toBe("read it");
    expect(lines(container)).toEqual([TOO_LARGE]);
  });

  it("still says so when the send is not accepted and the words come back", async () => {
    mocks.chatSend.mockRejectedValue("The connection was refused.");
    const { container, getByRole } = mount();
    await pickRefused(container);
    type(container, "read it ");

    fireEvent.click(getByRole("button", { name: "Send" }));

    await waitFor(() => expect(chatStore.status()).toBe("error"));
    await settle();
    expect(chatStore.draft()).toBe("read it");
    expect(lines(container)).toEqual([TOO_LARGE]);
  });

  it("still says so when an edit is not accepted and comes back to the field", async () => {
    mocks.chatSend.mockRejectedValue("The connection was refused.");
    await openChat();
    const { container } = mount();
    await chatStore.beginEdit(0);
    await pickFirst(container, "what does it argue @Big");
    await waitFor(() => expect(lines(container)).toEqual([TOO_LARGE]));

    press(container, "Enter");

    await waitFor(() => expect(chatStore.status()).toBe("error"));
    await settle();
    expect(chatStore.editing()).toBe(0);
    expect(lines(container)).toEqual([TOO_LARGE]);
  });

  it("says nothing of a pick made before the next one", async () => {
    const { container } = mount();
    await pickRefused(container);

    await pickFirst(container, "read @Small");

    await waitFor(() => expect(container.querySelectorAll(".chat-chip")).toHaveLength(1));
    expect(lines(container)).toEqual([]);
  });

  it("says nothing of a pick made before Add open file", async () => {
    mocks.activeTabs.mockReturnValue([{ id: "t1", source_path: SMALL, size_bytes: 9 }]);
    const { container, getByRole } = mount();
    await pickRefused(container);

    fireEvent.click(getByRole("button", { name: "Add open file" }));

    await waitFor(() => expect(container.querySelectorAll(".chat-chip")).toHaveLength(1));
    expect(lines(container)).toEqual([]);
  });

  it("takes the line with it when another chat empties the row", async () => {
    const { container } = mount();
    await pickRefused(container);

    chatStore.newChat();

    expect(lines(container)).toEqual([]);
  });

  it("takes with it the answer to a pick that lands after another chat opened", async () => {
    let refuse: () => void = () => undefined;
    mocks.chatAttachedSizes.mockReturnValue(
      new Promise((_, reject) => (refuse = () => reject(TOO_LARGE))),
    );
    const { container } = mount();
    await pickFirst(container);

    chatStore.newChat();
    refuse();
    await settle();

    expect(lines(container)).toEqual([]);
  });

  it("keeps the line of a pick made for the next one while the last is being sent", async () => {
    let accept: () => void = () => undefined;
    mocks.chatSend.mockReturnValue(
      new Promise((resolve) => (accept = () => resolve({ conversation_id: "c1", attached: [] }))),
    );
    const { container } = mount();
    type(container, "what does it argue");
    press(container, "Enter");
    await waitFor(() => expect(mocks.chatSend).toHaveBeenCalledTimes(1));
    await pickRefused(container);

    accept();
    await settle();

    expect(lines(container)).toEqual([TOO_LARGE]);
  });

  it("takes the line with it when an edit takes its place, or that edit is left", async () => {
    await openChat();
    const { container, getByRole } = mount();
    await pickRefused(container);

    await chatStore.beginEdit(0);
    expect(lines(container)).toEqual([]);

    press(container, "Escape");
    expect(chatStore.editing()).toBeNull();
    expect(lines(container)).toEqual([]);

    await chatStore.beginEdit(0);
    await pickFirst(container, "what does it argue @Big");
    await waitFor(() => expect(lines(container)).toEqual([TOO_LARGE]));
    fireEvent.click(getByRole("button", { name: "Cancel" }));
    expect(lines(container)).toEqual([]);
  });
});

describe("Enter pressed while a picked file is still being read", () => {
  /** Holds the read of a pick until it is told what it found. */
  function holdRead() {
    let answer: (found: number | string) => void = () => undefined;
    mocks.chatAttachedSizes.mockImplementationOnce(
      (paths: string[]) =>
        new Promise((resolve, reject) => {
          answer = (found) =>
            typeof found === "string"
              ? reject(found)
              : resolve(paths.map((path) => ({ path, key: path, bytes: found })));
        }),
    );
    return (found: number | string) => answer(found);
  }

  it("sends the file with the message", async () => {
    const answer = holdRead();
    const { container } = mount();
    await pickFirst(container, "read @Small");

    press(container, "Enter");
    await settle();
    expect(mocks.chatSend).not.toHaveBeenCalled();
    answer(9);

    await waitFor(() => expect(mocks.chatSend).toHaveBeenCalledTimes(1));
    expect(mocks.chatSend.mock.calls[0].slice(1, 3)).toEqual(["read", [SMALL]]);
  });

  it("sends nothing when the file is refused, and says why", async () => {
    const answer = holdRead();
    const { container } = mount();
    await pickFirst(container);

    press(container, "Enter");
    answer(TOO_LARGE);

    await waitFor(() => expect(lines(container)).toEqual([TOO_LARGE]));
    await settle();
    expect(mocks.chatSend).not.toHaveBeenCalled();
    expect(chatStore.draft()).toBe("read ");

    press(container, "Enter");
    await waitFor(() => expect(mocks.chatSend).toHaveBeenCalledTimes(1));
  });

  it("waits for each file, whichever was picked last", async () => {
    disk({ [BIG]: 9, [SMALL]: 9 });
    const answer = holdRead();
    const { container } = mount();
    await pickFirst(container, "read @Big");
    await pickFirst(container, "read @Small");
    await waitFor(() => expect(container.querySelectorAll(".chat-chip")).toHaveLength(1));

    press(container, "Enter");
    await settle();
    expect(mocks.chatSend).not.toHaveBeenCalled();
    answer(9);

    await waitFor(() => expect(mocks.chatSend).toHaveBeenCalledTimes(1));
    expect([...mocks.chatSend.mock.calls[0][2]].sort()).toEqual([BIG, SMALL]);
  });

  it("waits for a file added from the tab in front too", async () => {
    mocks.activeTabs.mockReturnValue([{ id: "t1", source_path: SMALL, size_bytes: 9 }]);
    const answer = holdRead();
    const { container, getByRole } = mount();
    type(container, "read it");
    fireEvent.click(getByRole("button", { name: "Add open file" }));

    press(container, "Enter");
    answer(9);

    await waitFor(() => expect(mocks.chatSend).toHaveBeenCalledTimes(1));
    expect(mocks.chatSend.mock.calls[0][2]).toEqual([SMALL]);
  });
});

describe("the line of a refused pick", () => {
  it("names the file where the reason does not", async () => {
    disk({ [BIG]: GONE });
    const { container } = mount();

    await pickFirst(container);

    await waitFor(() => expect(lines(container)).toEqual([`Ideas/Big.md: ${GONE}`]));
  });

  it("names the file the row has no room for", async () => {
    disk({ [BIG]: 9, [SMALL]: 9 }, 1);
    await chatStore.attachByPath(SMALL);
    const { container } = mount();

    await pickFirst(container);

    await waitFor(() => expect(lines(container)).toEqual([`Ideas/Big.md: ${TOO_MANY}`]));
  });

  it("names a file outside the notes folder by its path", async () => {
    const README = "/elsewhere/repo/README.md";
    disk({ [README]: GONE });
    mocks.candidates.mockResolvedValue([]);
    mocks.activeTabs.mockReturnValue([{ id: "t2", source_path: README, size_bytes: 9 }]);
    const { container } = mount();

    await pickFirst(container, "read @README");

    await waitFor(() => expect(lines(container)).toEqual([`${README}: ${GONE}`]));
  });

  it("is left to the chip of a file already on the row", async () => {
    await chatStore.followTab(front(BIG));
    const { container } = mount();
    const reads = mocks.chatAttachedSizes.mock.calls.length;

    await pickFirst(container);

    await waitFor(() => expect(mocks.chatAttachedSizes.mock.calls.length).toBeGreaterThan(reads));
    await settle();
    expect(lines(container)).toEqual([TOO_LARGE]);

    fireEvent.click(container.querySelector(".chat-chip-remove") as HTMLElement);
    expect(lines(container)).toEqual([]);
  });

  it("gives way to the file's chip while the row holds one", async () => {
    disk({ [BIG]: GONE, [SMALL]: 9 });
    const { container } = mount();
    await pickFirst(container);
    await waitFor(() => expect(lines(container)).toEqual([`Ideas/Big.md: ${GONE}`]));

    disk({ [BIG]: 9, [SMALL]: 9 });
    await chatStore.followTab(front(BIG));
    expect(lines(container)).toEqual([]);

    await chatStore.followTab({ ...front(SMALL), id: "t2" });
    expect(lines(container)).toEqual([`Ideas/Big.md: ${GONE}`]);
  });

  it("is said once where the row as a whole is refused in the same words", async () => {
    disk({ [BIG]: 9, [SMALL]: 9, "/notes/Other.md": 9 }, 1);
    mocks.folders.mockResolvedValue([{ folder: "Ideas", notes: 1 }]);
    mocks.notePathsInFolder.mockResolvedValue([BIG]);
    await chatStore.attachByPath(SMALL);
    await chatStore.followTab(front("/notes/Other.md"));
    const { container } = mount();
    expect(lines(container)).toEqual([TOO_MANY]);
    const reads = mocks.chatAttachedSizes.mock.calls.length;

    await pickFirst(container, "read @Ideas/");

    await waitFor(() => expect(mocks.chatAttachedSizes.mock.calls.length).toBeGreaterThan(reads));
    await settle();
    expect(lines(container)).toEqual([TOO_MANY]);
  });

  it("stands beside why the row as a whole is refused", async () => {
    disk({ [BIG]: TOO_LARGE, [SMALL]: 9, "/notes/Other.md": 9 }, 1);
    const { container } = mount();
    await pickFirst(container, "read @Small");
    await waitFor(() => expect(container.querySelectorAll(".chat-chip")).toHaveLength(1));
    await pickFirst(container, "read @Big");
    await waitFor(() => expect(lines(container)).toEqual([TOO_LARGE]));

    await chatStore.followTab(front("/notes/Other.md"));
    expect(lines(container)).toEqual([TOO_LARGE, TOO_MANY]);

    press(container, "Enter");

    await waitFor(() => expect(mocks.showToast).toHaveBeenCalledWith(TOO_MANY, "error"));
    await settle();
    expect(mocks.chatSend).not.toHaveBeenCalled();
    expect(lines(container)).toEqual([TOO_LARGE, TOO_MANY]);
  });
});
