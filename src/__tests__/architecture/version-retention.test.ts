import { describe, it, expect } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const POLICY = "crates/jotra-core/src/note_history/mod.rs";

/** Each place that tells a person how long Jotra keeps a version. */
const PLACES = [
  "docs/FEATURES.md",
  "src/components/SettingsModal/sections/Advanced.tsx",
  "site/src/pages/index.astro",
  "site/src/pages/docs/versions.astro",
  "site/src/pages/privacy.astro",
];

function read(path: string): string {
  return readFileSync(resolve(process.cwd(), path), "utf8")
    .replace(/&nbsp;/g, " ")
    .replace(/\s+/g, " ");
}

function retentionDays(): string {
  const days = read(POLICY).match(
    /pub const RETENTION: Duration = Duration::from_secs\((\d+) \* 24 \* 60 \* 60\);/,
  )?.[1];
  if (days === undefined) throw new Error(`${POLICY} no longer sets RETENTION as a count of days`);
  return days;
}

describe("how long a version is kept", () => {
  it.each(PLACES)("%s counts the days from the version that replaced it, once", (place) => {
    const days = retentionDays();
    const said = read(place).match(new RegExp(`[^.;]*\\b(?:${days}|thirty) days\\b[^.;]*`, "gi")) ?? [];
    expect(said).toEqual([
      expect.stringContaining(`for up to ${days} days after a newer version replaces it`),
    ]);
  });
});
