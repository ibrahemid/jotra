import { describe, it, expect } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

import { AGENT_MODE_NAME, AGENT_MODE_PREFIX, PROGRAM_NAMES } from "../../lib/program-names";

const ACTIVITY_RS = readFileSync(resolve(process.cwd(), "crates/jotra-core/src/activity.rs"), "utf8");

function serverTable(): Array<[string, string]> {
  const start = ACTIVITY_RS.indexOf("pub const PROGRAM_NAMES");
  expect(start, "PROGRAM_NAMES is declared in crates/jotra-core/src/activity.rs").toBeGreaterThan(-1);
  const body = ACTIVITY_RS.slice(start, ACTIVITY_RS.indexOf("];", start));
  return [...body.matchAll(/\("([^"]+)",\s*"([^"]+)"\)/g)].map((match) => [match[1]!, match[2]!]);
}

function serverText(name: string): string {
  const match = new RegExp(`pub const ${name}: &str = "([^"]+)";`).exec(ACTIVITY_RS);
  expect(match, `${name} is declared in crates/jotra-core/src/activity.rs`).not.toBeNull();
  return match![1]!;
}

describe("the app and the server show a known program by one name", () => {
  it("reads the server's table", () => {
    expect(serverTable()).toContainEqual(["claude-code", "Claude Code"]);
  });

  it("holds the same entries in the same order", () => {
    expect([...PROGRAM_NAMES]).toEqual(serverTable());
  });

  it("knows Claude Desktop's agent mode by one prefix and one name", () => {
    expect(AGENT_MODE_PREFIX).toBe(serverText("AGENT_MODE_PREFIX"));
    expect(AGENT_MODE_NAME).toBe(serverText("AGENT_MODE_NAME"));
  });
});
