// @vitest-environment node
import { spawn, type ChildProcess } from "node:child_process";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { afterAll, beforeAll, describe, expect, it } from "vitest";

const CAPTURE = resolve(__dirname, "..");

let host: ChildProcess;
let base = "";

beforeAll(async () => {
  host = spawn(process.execPath, [resolve(CAPTURE, "stub-host.mjs"), "0"]);
  base = await new Promise<string>((found, failed) => {
    host.once("error", failed);
    host.stdout?.once("data", (line: Buffer) => {
      const url = /http:\S+/.exec(line.toString())?.[0];
      if (url) found(url);
      else failed(new Error(`no address in ${line.toString()}`));
    });
  });
});

afterAll(() => {
  host.kill();
});

describe("the chat scene's stub host", () => {
  it("lists the model the scene's config names", async () => {
    const answer = await fetch(`${base}/models`);
    expect(answer.status).toBe(200);
    const { data } = (await answer.json()) as { data: { id: string }[] };
    const script = readFileSync(resolve(CAPTURE, "run.sh"), "utf8");
    const named = /AI_BASE_URL="http:\/\/127\.0\.0\.1:\$STUB_PORT\/v1"; AI_MODEL=(\S+)/.exec(script)?.[1];
    expect(data.map((model) => model.id)).toEqual([named]);
  });
});
