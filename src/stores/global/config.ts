import { createRoot, createSignal } from "solid-js";
import { createStore, reconcile, unwrap } from "solid-js/store";
import type {
  AppId,
  AiConfig,
  AppearanceConfig,
  ConfigDiagnostic,
  DictationConfig,
  FileExtension,
  SidebarSectionId,
  JotraConfig,
} from "../../types/config";
import * as api from "../../services/tauri";
import { dismissToast, showToast } from "./notifications";
import { SHIPPED_CAPTURE_CHORD, SHIPPED_WINDOW_CHORD } from "./hotkey";
import { logFailure } from "../../lib/log";
import { DEFAULT_IMAGE_FOLDER } from "../../lib/image-folder";
import { isSame, mergeChanges } from "../../lib/merge-changes";
import { knownSidebarSections, withSidebarSection } from "../../lib/sidebar-sections";
import { SIDEBAR } from "../../styles/generated/tokens";

// Singleton — app-global, not window-scoped (ADR-009 E3).
// Config is shared by every window; mutations persist to disk for all.

// Editor font bounds. The single source of truth for both the Settings input
// and the editor zoom commands — neither hardcodes its own range.
export const EDITOR_FONT_MIN = 8;
export const EDITOR_FONT_MAX = 72;
export const EDITOR_FONT_DEFAULT = 16;

export function clampEditorFontSize(size: number): number {
  if (!Number.isFinite(size)) return EDITOR_FONT_DEFAULT;
  return Math.min(EDITOR_FONT_MAX, Math.max(EDITOR_FONT_MIN, Math.round(size)));
}

// Sidebar width bounds (ADR-030 decision 3). The single source of truth for
// the drag handle, its keyboard steps and the persisted value, read from the
// tokens the stylesheet lays the panel out with.
export const SIDEBAR_WIDTH_MIN = Number.parseFloat(SIDEBAR.minWidth);
export const SIDEBAR_WIDTH_MAX = Number.parseFloat(SIDEBAR.maxWidth);
export const SIDEBAR_WIDTH_DEFAULT = Number.parseFloat(SIDEBAR.width);

export function clampSidebarWidth(width: number): number {
  if (!Number.isFinite(width)) return SIDEBAR_WIDTH_DEFAULT;
  return Math.min(SIDEBAR_WIDTH_MAX, Math.max(SIDEBAR_WIDTH_MIN, Math.round(width)));
}

// Panel width bounds. The panel takes the sidebar's numbers so the two edges
// of the window match, and its own constants so a later change to one bound
// cannot move the other edge by accident.
export const PANEL_WIDTH_MIN = 200;
export const PANEL_WIDTH_MAX = 320;
export const PANEL_WIDTH_DEFAULT = 240;

export function clampPanelWidth(width: number): number {
  if (!Number.isFinite(width)) return PANEL_WIDTH_DEFAULT;
  return Math.min(PANEL_WIDTH_MAX, Math.max(PANEL_WIDTH_MIN, Math.round(width)));
}

// Chat column bounds. Wider than the panel's range because the column holds a
// conversation and, while one is open, a proposal beside the note it changes.
export const CHAT_WIDTH_MIN = 320;
export const CHAT_WIDTH_MAX = 520;
export const CHAT_WIDTH_DEFAULT = 380;

export function clampChatWidth(width: number): number {
  if (!Number.isFinite(width)) return CHAT_WIDTH_DEFAULT;
  return Math.min(CHAT_WIDTH_MAX, Math.max(CHAT_WIDTH_MIN, Math.round(width)));
}

// Interface text bounds (spec A1). The settings row and the root token both
// read these; null keeps whatever size the platform layer already resolves.
export const INTERFACE_TEXT_MIN = 12;
export const INTERFACE_TEXT_MAX = 22;

export function clampInterfaceTextSize(size: number): number | null {
  if (!Number.isFinite(size)) return null;
  return Math.min(INTERFACE_TEXT_MAX, Math.max(INTERFACE_TEXT_MIN, Math.round(size)));
}

const DEFAULT_APPEARANCE: AppearanceConfig = {
  polarity: "system",
  accent: "pine",
  prose_face: "system",
  interface_text_size: null,
};

const DEFAULT_CONFIG: JotraConfig = {
  hotkey: { toggle: SHIPPED_WINDOW_CHORD, capture: SHIPPED_CAPTURE_CHORD },
  sidebar: {
    toggle: "CmdOrCtrl+\\",
    default_visible: false,
    position: "left",
    open: true,
    width: SIDEBAR_WIDTH_DEFAULT,
    collapsed: [],
    // Rust's `JotraConfig::default`: the file tree and search (ADR-042).
    hidden: ["recent"],
  },
  // Closed on a first launch: the window opens on a cursor and nothing else.
  panel: { open: false, width: PANEL_WIDTH_DEFAULT },
  chat_panel: { open: false, width: CHAT_WIDTH_DEFAULT },
  first_run: { hint_dismissed: false },
  editor: { font_size: EDITOR_FONT_DEFAULT, word_wrap: true, tab_size: 2, autosave_debounce_ms: 1000, markdown_editing: true, status_bar: true, status_bar_counts: false, reading_width: false, reading_measure: "medium", load_remote_images: false },
  window: { width: 1100, height: 720, maximized: false },
  keybindings: {},
  history: { max_entries: 500 },
  theme: { preset: "writ-light", overrides: {} },
  appearance: DEFAULT_APPEARANCE,
  files: { default_extension: "txt", image_folder: DEFAULT_IMAGE_FOLDER },
  preview: {
    default_layout_html: "split",
    default_layout_markdown: "inline",
    live_render_threshold_mb: 1,
    render_confirm_threshold_mb: 5,
    render_refuse_threshold_mb: 50,
    debounce_ms: 200,
  },
  workspace: { root: null },
  inbox: { path: null, focus: true },
  updater: { auto_check: true },
  ai: {
    provider: "ollama",
    base_url: "",
    model: "",
    consented_hosts: [],
    rewrite: { enabled: false },
    chat: { enabled: false, model: "", model_provider: "" },
  },
  mcp: { enabled: false, approved_clients: [] },
  spelling: { enabled: false, dialect: "american", ignored_words: [] },
  apps: { connections: false, graph: false, tags: false, offers: true, offered: [], opened: [] },
  dictation: {
    enabled: false,
    provider: "openai",
    base_url: "",
    model: "gpt-transcribe",
    language: "",
    clean_up: false,
    consented_hosts: [],
  },
};

const PERSIST_DEBOUNCE_MS = 750;

/** A plain copy of a config, sharing nothing with the store. The store adopts
 * and mutates the objects it is given, and the config is JSON-shaped because
 * it arrives over IPC. */
function plainCopy(config: JotraConfig): JotraConfig {
  return JSON.parse(JSON.stringify(unwrap(config))) as JotraConfig;
}

// A config written before Jotra had a format to ask about carries no [files]
// table, and one written by hand can carry a word that is neither extension.
// Both answer the same way the first launch answers when nobody has chosen.
function knownExtension(value: unknown): FileExtension {
  return value === "md" || value === "txt" ? value : DEFAULT_CONFIG.files.default_extension;
}

const APP_IDS: readonly AppId[] = [
  "chat",
  "rewrite",
  "programs",
  "connections",
  "graph",
  "tags",
  "dictation",
];

/** The apps a list names, once each in the order written, leaving out a word
 * that names none (as Rust reads `[apps] offered` and `opened`). */
function knownApps(value: unknown): AppId[] {
  if (!Array.isArray(value)) return [];
  const known: AppId[] = [];
  for (const word of value) {
    const app = APP_IDS.find((id) => id === word);
    if (app && !known.includes(app)) known.push(app);
  }
  return known;
}

/** Whether `app` is on in `config`. */
export function isAppOnIn(config: JotraConfig, app: AppId): boolean {
  switch (app) {
    case "chat":
      return config.ai.chat.enabled;
    case "rewrite":
      return config.ai.rewrite.enabled;
    case "programs":
      return config.mcp.enabled;
    case "connections":
      return config.apps.connections;
    case "graph":
      return config.apps.graph;
    case "tags":
      return config.apps.tags;
    case "dictation":
      return config.dictation.enabled;
  }
}

/** `config` with `app` switched, on the key that app is read from. */
export function withApp(config: JotraConfig, app: AppId, on: boolean): JotraConfig {
  switch (app) {
    case "chat":
      return { ...config, ai: { ...config.ai, chat: { ...config.ai.chat, enabled: on } } };
    case "rewrite":
      return { ...config, ai: { ...config.ai, rewrite: { ...config.ai.rewrite, enabled: on } } };
    case "programs":
      return { ...config, mcp: { ...config.mcp, enabled: on } };
    case "connections":
    case "graph":
    case "tags":
      return { ...config, apps: { ...config.apps, [app]: on } };
    case "dictation":
      return { ...config, dictation: { ...config.dictation, enabled: on } };
  }
}

function normalizeIncomingConfig(incoming: JotraConfig): JotraConfig {
  return {
    ...incoming,
    sidebar: {
      ...incoming.sidebar,
      width: clampSidebarWidth(incoming.sidebar?.width ?? SIDEBAR_WIDTH_DEFAULT),
      collapsed: knownSidebarSections(incoming.sidebar?.collapsed),
      hidden: knownSidebarSections(incoming.sidebar?.hidden),
    },
    panel: {
      open: incoming.panel?.open ?? false,
      width: clampPanelWidth(incoming.panel?.width ?? PANEL_WIDTH_DEFAULT),
    },
    chat_panel: {
      open: incoming.chat_panel?.open ?? false,
      width: clampChatWidth(incoming.chat_panel?.width ?? CHAT_WIDTH_DEFAULT),
    },
    first_run: {
      hint_dismissed: incoming.first_run?.hint_dismissed ?? false,
    },
    files: {
      default_extension: knownExtension(incoming.files?.default_extension),
      image_folder:
        typeof incoming.files?.image_folder === "string"
          ? incoming.files.image_folder
          : DEFAULT_IMAGE_FOLDER,
    },
    workspace: { root: incoming.workspace?.root ?? null },
    inbox: {
      path: incoming.inbox?.path ?? null,
      focus: incoming.inbox?.focus ?? true,
    },
    updater: {
      auto_check: incoming.updater?.auto_check ?? true,
    },
    appearance: {
      polarity: incoming.appearance?.polarity ?? DEFAULT_APPEARANCE.polarity,
      accent: incoming.appearance?.accent ?? DEFAULT_APPEARANCE.accent,
      prose_face: incoming.appearance?.prose_face ?? DEFAULT_APPEARANCE.prose_face,
      interface_text_size: incoming.appearance?.interface_text_size ?? null,
    },
    // The new shape only. An older `[ai]` table is migrated once, in Rust
    // (`AiConfigOnDisk`), so a second copy of those rules cannot drift from it.
    ai: {
      provider: incoming.ai?.provider ?? "ollama",
      base_url: incoming.ai?.base_url ?? "",
      model: incoming.ai?.model ?? "",
      consented_hosts: incoming.ai?.consented_hosts ?? [],
      rewrite: { enabled: incoming.ai?.rewrite?.enabled ?? false },
      chat: {
        enabled: incoming.ai?.chat?.enabled ?? false,
        model: incoming.ai?.chat?.model ?? "",
        model_provider: incoming.ai?.chat?.model_provider ?? "",
      },
    },
    mcp: {
      enabled: incoming.mcp?.enabled ?? false,
      approved_clients: incoming.mcp?.approved_clients ?? [],
    },
    apps: {
      connections: incoming.apps?.connections ?? false,
      graph: incoming.apps?.graph ?? false,
      tags: incoming.apps?.tags ?? false,
      offers: incoming.apps?.offers ?? true,
      offered: knownApps(incoming.apps?.offered),
      opened: knownApps(incoming.apps?.opened),
    },
    spelling: {
      enabled: incoming.spelling?.enabled ?? false,
      dialect: incoming.spelling?.dialect ?? "american",
      ignored_words: incoming.spelling?.ignored_words ?? [],
    },
    dictation: normalizeDictation(incoming.dictation),
  };
}

// An absent `engine` stays absent: Rust resolves it per machine.
function normalizeDictation(incoming: Partial<DictationConfig> | undefined): DictationConfig {
  const defaults = DEFAULT_CONFIG.dictation;
  const engine = incoming?.engine;
  const provider = incoming?.provider;
  return {
    enabled: incoming?.enabled ?? defaults.enabled,
    ...(engine === "api" || engine === "on_device" ? { engine } : {}),
    provider:
      provider === "openai" || provider === "groq" || provider === "custom"
        ? provider
        : defaults.provider,
    base_url: incoming?.base_url ?? defaults.base_url,
    model: incoming?.model ?? defaults.model,
    language: incoming?.language ?? defaults.language,
    clean_up: incoming?.clean_up ?? defaults.clean_up,
    consented_hosts: incoming?.consented_hosts ?? [],
  };
}

/** What the notice says about the values in config.toml Jotra could not use,
 * or `null` when there are none. Names the first by key and line. A launch
 * falls back to defaults for them; a reload changes nothing. */
export function unreadValuesNotice(
  unread: readonly ConfigDiagnostic[],
  isReload = false,
): string | null {
  const [first] = unread;
  if (!first) return null;
  const tail = "Settings won't be saved until the file is fixed.";
  const inUse = (defaults: string) => (isReload ? "kept the settings in use" : defaults);
  if (first.encoding) {
    return `config.toml is not saved as UTF-8, so Jotra could not read it and ${inUse("is using default settings")}. ${tail}`;
  }
  if (!first.key) {
    return `Jotra could not read config.toml (line ${first.line}) and ${inUse("is using default settings")}. ${tail}`;
  }
  const others = unread.length - 1;
  if (others === 0) {
    return `Jotra could not read ${first.key} on line ${first.line} of config.toml and ${inUse("is using its default")}. ${tail}`;
  }
  const more = others === 1 ? "1 other value" : `${others} other values`;
  return `Jotra could not read ${first.key} on line ${first.line} of config.toml and ${more}, and ${inUse("is using defaults for them")}. ${tail}`;
}

/** Something sent to Rust: each field `to` holds differently from `from`. */
interface SentChange {
  from: JotraConfig;
  to: JotraConfig;
  /** Whether the window shows it. A save shows once Rust has taken it. */
  isShown: boolean;
  isTaken: boolean;
}

function withChange(config: JotraConfig, change: SentChange): JotraConfig {
  return mergeChanges(change.from, change.to, config);
}

function withoutChange(config: JotraConfig, change: SentChange): JotraConfig {
  return mergeChanges(change.to, change.from, config);
}

/**
 * The settings, as a store read field by field (ADR-048).
 *
 * `config()` answers the store itself, so an effect that reads
 * `config().editor.font_size` reruns when that field changes and for nothing
 * else. Every write goes through a section setter or through `reconcile`,
 * which changes only the fields whose value differs: a reload of a file that
 * changed one value, or a whole-config save from Settings, reruns the readers
 * of that value alone.
 *
 * A change made here and the copy Rust holds meet field by field, in both
 * directions. A reload leaves a change that is not written yet as it is, and a
 * write goes out with the copy it was made from, so Rust puts only what
 * changed onto its own.
 */
function createConfigStore() {
  const [state, setState] = createStore<JotraConfig>(plainCopy(DEFAULT_CONFIG));
  // What Rust last answered or took, and what has gone to it since, in the
  // order sent. Rust takes writes in that order; its answers may not keep it.
  let base = plainCopy(DEFAULT_CONFIG);
  let sent: SentChange[] = [];
  // Each `getConfig` is numbered. An answer to one up to `outdated` may be
  // from before `base` last moved, and is asked for again.
  let asked = 0;
  let outdated = 0;
  // How many answers `base` was taken from.
  let reads = 0;
  // Whether the first load has answered, read or failed. Window state derived
  // from the config waits for it, so a launch does not show the defaults'
  // layout before the stored one.
  const [loaded, setLoaded] = createSignal(false);
  let flushTimer: ReturnType<typeof setTimeout> | null = null;
  // Config reloads on every `config:changed` event and persists on a debounce,
  // so a lasting failure would toast on repeat. Each is reported once and
  // re-armed by the next success.
  let loadFailureReported = false;
  let persistFailureReported = false;
  let unreadNotice: { id: number; names: string | null } | null = null;

  const config = (): JotraConfig => state;

  /** Shows the notice naming the values config.toml holds that Jotra could
   * not use, leaves it up while a reload stops on the same ones, and takes it
   * down once a reload reads the file in full. */
  async function noticeUnreadValues(isReload = false): Promise<void> {
    let unread: ConfigDiagnostic[];
    try {
      unread = await api.getConfigDiagnostics();
    } catch {
      logFailure("unread settings could not be listed");
      return;
    }
    const names = unreadValuesNotice(unread);
    if (unreadNotice !== null && unreadNotice.names !== names) {
      dismissToast(unreadNotice.id);
      unreadNotice = null;
    }
    const text = unreadValuesNotice(unread, isReload);
    if (text !== null && unreadNotice === null) {
      unreadNotice = { id: showToast(text, "warning", 0), names };
    }
  }

  /** What the window shows, less the changes made here and not sent. */
  function settled(): JotraConfig {
    return sent.filter((change) => change.isShown).reduce(withChange, base);
  }

  /** Moves on to what Rust holds now, and keeps the changes not sent. */
  function follow(nextBase: JotraConfig, nextSent: SentChange[] = sent) {
    const before = settled();
    base = nextBase;
    sent = nextSent;
    setState(reconcile(plainCopy(mergeChanges(before, plainCopy(state), settled()))));
  }

  async function load(): Promise<boolean> {
    try {
      let question: number;
      let answer: JotraConfig;
      do {
        question = ++asked;
        answer = await api.getConfig();
      } while (question <= outdated);
      outdated = question;
      reads++;
      // A write answered before this was asked is in the answer already.
      const out = sent.filter((change) => !change.isTaken);
      follow(plainCopy(normalizeIncomingConfig(answer)), out);
      loadFailureReported = false;
      return true;
    } catch {
      follow(plainCopy(DEFAULT_CONFIG));
      if (loadFailureReported) return false;
      loadFailureReported = true;
      logFailure("settings could not be read");
      showToast("Could not read your settings. Jotra is using defaults.", "error", 8000);
      return false;
    } finally {
      setLoaded(true);
    }
  }

  /** What was changed here and is not sent. */
  function unsent(): SentChange {
    return { from: settled(), to: plainCopy(state), isShown: true, isTaken: false };
  }

  /** Sends Rust `changes`, each made on the one before it, as one write. A
   * refused one counts as not sent, so what the window shows goes with the
   * next write. */
  async function send(...changes: SentChange[]): Promise<void> {
    const readsBefore = reads;
    const config = changes[changes.length - 1].to;
    const from = changes.reduceRight(withoutChange, config);
    sent = [...sent, ...changes];
    try {
      await api.updateConfig(config, from);
    } catch (error) {
      sent = sent.filter((change) => !changes.includes(change));
      throw error;
    }
    outdated = asked;
    const now = sent.map((change) =>
      changes.includes(change) ? { ...change, isShown: true, isTaken: true } : change,
    );
    const firstOut = now.findIndex((change) => !change.isTaken);
    const taken = firstOut < 0 ? now : now.slice(0, firstOut);
    follow(taken.reduce(withChange, base), now.slice(taken.length));
    // What was read while this was out may hold an edit made after it.
    if (reads !== readsBefore) void load();
  }

  /** Writes a whole config built from the one shown, along with the changes
   * made here before it. The window shows it once Rust has taken it. */
  async function save(updated: JotraConfig): Promise<void> {
    const made = unsent();
    const to = plainCopy(normalizeIncomingConfig(updated));
    let from = made.to;
    for (const section of Object.keys(from) as (keyof JotraConfig)[]) {
      // A section built anew that holds what shows already is put back over the
      // saves still out, any of which may yet be refused. One handed on as it
      // stands here is not part of this save.
      if (updated[section] === state[section] || !isSame(to[section], from[section])) continue;
      const others = sent.filter((change) => !isSame(change.to[section], to[section]));
      from = { ...from, [section]: others.reduce(withChange, base)[section] };
    }
    await send(made, { from, to, isShown: false, isTaken: false });
  }

  /** Moves on to sections Rust has written itself, so nothing here sends their
   * old values back. Jotra's own writes are stamped into the watcher's ignore
   * set: nothing else tells this store the file moved. */
  function noteWritten(sections: Partial<JotraConfig>) {
    outdated = asked;
    follow(plainCopy({ ...base, ...sections }));
  }

  /** Puts a connection Rust has already written into the running config.
   *
   * `ai_set_provider` saves the file itself and answers what it saved, so the
   * surface that asked for the change applies that answer rather than reading
   * the file back and racing whatever else is writing it. */
  function applyAi(ai: AiConfig) {
    noteWritten({ ai });
  }

  // Optimistically apply a new editor font size and persist it through the
  // same config layer the Settings input uses (single source of truth). The
  // write is debounced so a fast zoom (Cmd+scroll, key repeat) coalesces into
  // one disk write while the editor reflows instantly off the store.
  function setEditorFontSize(size: number) {
    const clamped = clampEditorFontSize(size);
    if (state.editor.font_size === clamped) return;
    setState("editor", "font_size", clamped);
    schedulePersist();
  }

  /** Switches spell check on or off and writes the config. */
  function setSpellingEnabled(enabled: boolean): Promise<void> {
    const current = config();
    return save({ ...current, spelling: { ...current.spelling, enabled } });
  }

  // The drag handle commits on release, the keyboard on each step; both go
  // through the same debounce as every other setting.
  function setSidebarWidth(width: number) {
    const clamped = clampSidebarWidth(width);
    if (state.sidebar.width === clamped) return;
    setState("sidebar", "width", clamped);
    schedulePersist();
  }

  /** Shows or hides the sidebar. The window reads its open state from here,
   * so the change shows at once and the file follows. */
  function setSidebarOpen(open: boolean) {
    if (state.sidebar.open === open) return;
    setState("sidebar", "open", open);
    persistNow();
  }

  function isSidebarSectionCollapsed(id: SidebarSectionId): boolean {
    return state.sidebar.collapsed.includes(id);
  }

  function isSidebarSectionHidden(id: SidebarSectionId): boolean {
    return state.sidebar.hidden.includes(id);
  }

  // A fold is restored on the next launch, so it is written like the width:
  // once per flip, on the shared debounce.
  function setSidebarSectionCollapsed(id: SidebarSectionId, collapsed: boolean) {
    const current = state.sidebar.collapsed;
    const next = withSidebarSection(current, id, collapsed);
    if (next === current) return;
    setState("sidebar", "collapsed", [...next]);
    schedulePersist();
  }

  function setSidebarSectionHidden(id: SidebarSectionId, hidden: boolean) {
    const current = state.sidebar.hidden;
    const next = withSidebarSection(current, id, hidden);
    if (next === current) return;
    setState("sidebar", "hidden", [...next]);
    schedulePersist();
  }

  // The panel's toggle writes on each flip and its drag handle on release;
  // both go through the same debounce as every other setting.
  function setPanelOpen(open: boolean) {
    if (state.panel.open === open) return;
    setState("panel", "open", open);
    schedulePersist();
  }

  function setPanelWidth(width: number) {
    const clamped = clampPanelWidth(width);
    if (state.panel.width === clamped) return;
    setState("panel", "width", clamped);
    schedulePersist();
  }

  // The chat column remembers what the panel beside the note remembers, in
  // the same file and on the same debounce.
  function setChatPanelOpen(open: boolean) {
    if (state.chat_panel.open === open) return;
    setState("chat_panel", "open", open);
    schedulePersist();
  }

  function setChatPanelWidth(width: number) {
    const clamped = clampChatWidth(width);
    if (state.chat_panel.width === clamped) return;
    setState("chat_panel", "width", clamped);
    schedulePersist();
  }

  async function writeCurrent(): Promise<void> {
    const made = unsent();
    if (isSame(made.from, made.to)) return;
    await send(made).then(
      () => {
        persistFailureReported = false;
      },
      () => {
        if (persistFailureReported) return;
        persistFailureReported = true;
        logFailure("settings could not be written");
        showToast("Could not save your settings. The change applies to this session only.", "error");
      },
    );
  }

  function schedulePersist() {
    if (flushTimer) clearTimeout(flushTimer);
    flushTimer = setTimeout(() => {
      flushTimer = null;
      void writeCurrent();
    }, PERSIST_DEBOUNCE_MS);
  }

  /** Writes at once, taking any debounced change with it. */
  function persistNow() {
    if (flushTimer) {
      clearTimeout(flushTimer);
      flushTimer = null;
    }
    void writeCurrent();
  }

  /** Writes a change still waiting, on the debounce or since its write was
   * refused, for quit and close. */
  async function flushPending(): Promise<void> {
    if (flushTimer) clearTimeout(flushTimer);
    flushTimer = null;
    await writeCurrent();
  }

  /** Records that the hint is gone, as Rust has already written. */
  function noteFirstRunHintDismissed() {
    if (base.first_run.hint_dismissed) return;
    noteWritten({ first_run: { ...base.first_run, hint_dismissed: true } });
  }

  /** Whether `app` is on, read from the key that app has always used
   * (`JotraConfig::is_app_on` in Rust). Reactive. */
  function isAppOn(app: AppId): boolean {
    return isAppOnIn(state, app);
  }

  /** Turns an app on or off and writes the config at once, so the menu bar
   * Rust draws from the file follows the switch. */
  async function setAppOn(app: AppId, on: boolean): Promise<void> {
    if (isAppOnIn(state, app) === on) return;
    await save(withApp(state, app, on));
  }

  // The three below change what Jotra does next rather than what it shows, and
  // each is read again before the file could be: they are set here at once
  // and written straight after, so an app switched on in the same moment
  // cannot write a copy without them.

  /** Whether an app that is off may be offered when a file shows a use for
   * it. Reactive. */
  function appOffersOn(): boolean {
    return state.apps.offers ?? true;
  }

  function setAppOffersOn(on: boolean) {
    if (appOffersOn() === on) return;
    setState("apps", "offers", on);
    persistNow();
  }

  /** Whether `app` has been offered already. Reactive. */
  function wasAppOffered(app: AppId): boolean {
    return (state.apps.offered ?? []).includes(app);
  }

  /** Records that `app` has been offered, so it is never offered again. */
  function noteAppOffered(app: AppId) {
    if (wasAppOffered(app)) return;
    setState("apps", "offered", [...(state.apps.offered ?? []), app]);
    persistNow();
  }

  /** Whether a first switch-on has opened `app` already. Reactive. */
  function wasAppOpened(app: AppId): boolean {
    return (state.apps.opened ?? []).includes(app);
  }

  /** Records that each of `apps` has been opened by its first switch-on. */
  function noteAppsOpened(apps: readonly AppId[]) {
    const fresh = [...new Set(apps)].filter((app) => !wasAppOpened(app));
    if (fresh.length === 0) return;
    setState("apps", "opened", [...(state.apps.opened ?? []), ...fresh]);
    persistNow();
  }

  /** Records apps Rust has already switched on (the first launch). */
  function noteAppsOn(apps: readonly AppId[]) {
    noteWritten(apps.reduce((config, app) => withApp(config, app, true), base));
  }

  /** Records the format Rust has already written (`finish_first_run`). */
  function noteDefaultExtension(extension: FileExtension) {
    if (base.files.default_extension === extension) return;
    noteWritten({ files: { ...base.files, default_extension: extension } });
  }

  return {
    config,
    loaded,
    load,
    noticeUnreadValues,
    save,
    setSpellingEnabled,
    flushPending,
    applyAi,
    setEditorFontSize,
    setSidebarWidth,
    setSidebarOpen,
    isSidebarSectionCollapsed,
    isSidebarSectionHidden,
    setSidebarSectionCollapsed,
    setSidebarSectionHidden,
    setPanelOpen,
    setPanelWidth,
    setChatPanelOpen,
    setChatPanelWidth,
    noteFirstRunHintDismissed,
    noteDefaultExtension,
    isAppOn,
    setAppOn,
    noteAppsOn,
    appOffersOn,
    setAppOffersOn,
    wasAppOffered,
    noteAppOffered,
    wasAppOpened,
    noteAppsOpened,
  };
}

export const configStore = createRoot(createConfigStore);
