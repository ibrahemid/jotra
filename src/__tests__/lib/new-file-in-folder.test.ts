import { beforeEach, describe, expect, it, vi } from "vitest";

const h = vi.hoisted(() => ({ newFile: vi.fn(), showToast: vi.fn() }));

vi.mock("../../stores/global/workspace", () => ({
  workspaceStore: { newFile: h.newFile, root: () => "/w" },
}));
vi.mock("../../stores/global/notifications", () => ({ showToast: h.showToast }));
vi.mock("../../lib/log", () => ({ logFailure: vi.fn() }));

import { createFileInOpenedFolder } from "../../lib/note-actions";

const open = vi.fn(async () => null);

beforeEach(() => {
  vi.clearAllMocks();
});

describe("New file… in the opened folder", () => {
  it("opens the file made where the person said", async () => {
    h.newFile.mockResolvedValue({ path: "/w/src/plan.md", existed: false });
    await createFileInOpenedFolder("/w/src", open);
    expect(h.newFile).toHaveBeenCalledWith("/w/src");
    expect(open).toHaveBeenCalledWith("/w/src/plan.md");
    expect(h.showToast).not.toHaveBeenCalled();
  });

  it("says a file already there was opened and not replaced", async () => {
    h.newFile.mockResolvedValue({ path: "/w/src/plan.md", existed: true });
    await createFileInOpenedFolder("/w/src", open);
    expect(open).toHaveBeenCalledWith("/w/src/plan.md");
    expect(h.showToast).toHaveBeenCalledWith('"plan.md" was already there. It was opened, not replaced.');
  });

  it("does nothing when the panel was cancelled", async () => {
    h.newFile.mockResolvedValue(null);
    await createFileInOpenedFolder("/w/src", open);
    expect(open).not.toHaveBeenCalled();
    expect(h.showToast).not.toHaveBeenCalled();
  });

  it("says why no file could be made, and opens nothing", async () => {
    h.newFile.mockRejectedValue("ERR_FOLDER_NOT_WRITABLE: the folder would not take it");
    await createFileInOpenedFolder("/w/src", open);
    expect(open).not.toHaveBeenCalled();
    expect(h.showToast).toHaveBeenCalledWith(
      "Could not create the file: the folder this file is in cannot be written to, so nothing was written.",
      "error",
    );
  });
});
