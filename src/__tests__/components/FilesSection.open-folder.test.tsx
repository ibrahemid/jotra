import { describe, it, expect, vi, afterEach } from "vitest";
import { render, cleanup, fireEvent } from "@solidjs/testing-library";
import { createSignal } from "solid-js";

const h = vi.hoisted(() => ({
  root: (() => null) as () => string | null,
  hidden: (() => false) as () => boolean,
  execute: vi.fn(),
}));

vi.mock("../../components/WindowProvider/WindowProvider", () => ({
  useWindow: () => ({ sidebar: { selectedTag: () => null } }),
}));
vi.mock("../../stores/global/workspace", () => ({ workspaceStore: { root: () => h.root() } }));
vi.mock("../../stores/global/sidebar-folder", () => ({
  sidebarFolderStore: { tree: () => null, showsNotes: () => true },
}));
vi.mock("../../stores/global/config", () => ({
  configStore: { isSidebarSectionHidden: () => h.hidden() },
}));
vi.mock("../../commands/registry", () => ({ executeCommand: h.execute }));
vi.mock("../../components/Sidebar/FileTree", () => ({ default: () => null }));
vi.mock("../../components/Sidebar/SidebarEmpty", () => ({ default: () => null }));

import FilesSection from "../../components/Sidebar/FilesSection";

afterEach(cleanup);

describe("the folder button above the tree", () => {
  it("opens the folder picker, and goes once a folder is open", () => {
    const [root, setRoot] = createSignal<string | null>(null);
    h.root = root;
    const { queryByText, getByText } = render(() => <FilesSection />);

    fireEvent.click(getByText("Open a folder"));
    expect(h.execute).toHaveBeenCalledWith("workspace.openFolder");

    setRoot("/w");
    expect(queryByText("Open a folder")).toBeNull();
  });

  it("is hidden with the section it belongs to", () => {
    h.root = () => null;
    h.hidden = () => true;
    const { queryByText } = render(() => <FilesSection />);
    expect(queryByText("Open a folder")).toBeNull();
  });
});
