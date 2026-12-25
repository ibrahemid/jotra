import { createSignal, createRoot } from "solid-js";
import { aiProviders, type AiProviderGroup, type AiProviderInfo } from "../../services/tauri";

export type { AiProviderGroup, AiProviderInfo };

/** The provider id of Apple's on-device model, which serves Rewrite only. */
export const ON_DEVICE_PROVIDER = "apple";

/** What chat says while the connection is the on-device model. */
export const REWRITE_ONLY_MESSAGE =
  "Apple's on-device model works with Rewrite only. Choose another provider for chat.";

/** The heading each group carries in the picker, in the order they are shown:
 * what already runs on the machine first. */
export const PROVIDER_GROUP_LABELS: Record<AiProviderGroup, string> = {
  on_device: "Built into macOS",
  local: "Running on this machine",
  hosted: "Hosted",
  custom: "Custom (OpenAI-compatible)",
};

export const PROVIDER_GROUP_ORDER: AiProviderGroup[] = ["on_device", "local", "hosted", "custom"];

export interface ProviderGroupedOptions {
  group: AiProviderGroup;
  label: string;
  providers: AiProviderInfo[];
}

/** Groups the table for the picker, dropping a group the table does not fill. */
export function groupProviders(rows: readonly AiProviderInfo[]): ProviderGroupedOptions[] {
  return PROVIDER_GROUP_ORDER.map((group) => ({
    group,
    label: PROVIDER_GROUP_LABELS[group],
    providers: rows.filter((row) => row.group === group),
  })).filter((entry) => entry.providers.length > 0);
}

// Singleton state — Jotra is single-window. The table is data Rust owns, so it
// is fetched once and read synchronously afterwards by the picker, the probe
// and `connectionDisplay`. Only the on-device row can change while the app
// runs: a machine without it is still shown the row while it is configured.
function createAiProvidersStore() {
  const [rows, setRows] = createSignal<AiProviderInfo[]>([]);
  let inFlight: Promise<void> | null = null;

  async function load(): Promise<void> {
    if (rows().length > 0) return;
    if (inFlight) {
      await inFlight;
      return;
    }
    inFlight = aiProviders()
      .then((table) => {
        setRows(table);
      })
      .catch(() => {
        setRows([]);
      })
      .finally(() => {
        inFlight = null;
      });
    await inFlight;
  }

  /** Reads the table again, keeping the rows shown when that fails. */
  async function refresh(): Promise<void> {
    if (inFlight) await inFlight;
    try {
      setRows(await aiProviders());
    } catch {
      return;
    }
  }

  function byId(id: string): AiProviderInfo | null {
    return rows().find((row) => row.id === id) ?? null;
  }

  return {
    rows,
    grouped: () => groupProviders(rows()),
    load,
    refresh,
    byId,
    /** The group a provider id belongs to, or `null` while the table is
     * unloaded or the id is not in it. */
    groupOf: (id: string): AiProviderGroup | null => byId(id)?.group ?? null,
  };
}

export type AiProvidersStore = ReturnType<typeof createAiProvidersStore>;
export const aiProvidersStore = createRoot(createAiProvidersStore);
