import assert from "node:assert/strict";
import { type ChildProcess, spawn } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

import { described } from "../described.ts";
import { Home } from "../served.ts";

const RUNNER = new URL("../corpus/replay.ts", import.meta.url).pathname;

/** A server that listens, takes connections and never answers. It writes its process id. */
const MUTE = `
import { writeFileSync } from "node:fs";
import { createServer } from "node:net";
const at = process.argv[process.argv.indexOf("--unix") + 1];
writeFileSync(process.env.MUTE_PIDS + "/" + process.pid, "");
createServer(() => {}).listen(at, () => console.log("listening on adt://" + at));
`;

const CONNECT = { op: "connect", line: 7, role: "owner", bundle: null, bind: null, expected: "bound" };

const CALL = {
  ...{ op: "call", line: 7, role: "owner", bundle: "web-1.0", name: "named", ordinal: 1, args: "0161" },
  ...{ args_value: { n: "a" }, txn: null, request: null, cancel: false, expected: "bound" },
};

function trace(ops: readonly object[]): object {
  return {
    ...{ format: "adtb-trace", version: 6, case: "c", client_id: "00".repeat(16), passwords: { owner: "p" } },
    ...{ setup_roles: ["owner"], deploy: [], database: "db", settings: [], cut: null, left_out: {} },
    ...{ typed: 0, ops },
  };
}

/** Write each of `traces` under `home` with an observed file of an earlier replay. */
function placed(home: Home, traces: { readonly [name: string]: object }): void {
  writeFileSync(join(home.path, "mute.mjs"), MUTE);
  const script = `#!/bin/sh\nexec "${process.execPath}" "${join(home.path, "mute.mjs")}" "$@"\n`;
  writeFileSync(join(home.path, "adtb"), script, { mode: 0o755 });
  mkdirSync(join(home.path, "pids"), { recursive: true });
  for (const [name, trace] of Object.entries(traces)) {
    const at = join(home.path, "traces", name);
    mkdirSync(join(at, "setup"), { recursive: true });
    writeFileSync(join(at, "trace.json"), JSON.stringify(trace));
    writeFileSync(join(at, "observed-typescript.json"), "{}");
  }
}

function started(home: Home, ...args: string[]): { child: ChildProcess; ended: Promise<string> } {
  const all = [RUNNER, "--traces", join(home.path, "traces"), "--adtb", join(home.path, "adtb"), ...args];
  const env = { ...process.env, MUTE_PIDS: join(home.path, "pids") };
  const child = spawn(process.execPath, all, { stdio: ["ignore", "pipe", "pipe"], env });
  let printed = "";
  child.stdout.setEncoding("utf8").on("data", (text) => {
    printed += text;
  });
  child.stderr.setEncoding("utf8").on("data", (text) => {
    printed += text;
  });
  return { child, ended: new Promise((resolve) => child.on("close", () => resolve(printed))) };
}

/** Wait until `is` holds, failing after 20 s. */
async function until(is: () => boolean, what: string): Promise<void> {
  for (let i = 0; i < 1000; i++) {
    if (is()) return;
    await new Promise<void>((resolve) => setTimeout(resolve, 20));
  }
  assert.fail(what);
}

/** Returns whether the process `pid` ended, whoever is to reap it. */
function gone(pid: string): boolean {
  try {
    return /^\d+ \(.*\) [ZX]/s.test(readFileSync(`/proc/${pid}/stat`, "utf8"));
  } catch {
    return true;
  }
}

test("a trace that gets no reply or states what is unknown ends by its name with no observed file", async () => {
  const home = new Home();
  placed(home, {
    "a/mute": trace([CONNECT]),
    "a/unknown": trace([{ ...CONNECT, op: "listen" }]),
    "a/added": trace([{ ...CONNECT, deadline: 1 }]),
    "b/undescribed": trace([CALL]),
    "b/unnamed": trace([{ ...CALL, name: "other" }]),
    "b/misread": trace([{ ...CALL, args_value: { n: "b" } }]),
  });
  for (const name of ["b/unnamed", "b/misread"]) {
    const at = join(home.path, "traces", name, "bundles");
    mkdirSync(at, { recursive: true });
    const params = [{ name: "n", type: { kind: "Text" } }] as const;
    writeFileSync(join(at, "web-1.0.json"), described([{ name: "named", params, result: { kind: "Text" } }]));
  }
  const { child, ended } = started(home, "--reply-ms", "300");
  try {
    const printed = await ended;
    assert.equal(child.exitCode, 1, printed);
    const at = (name: string): string => join(home.path, "traces", name);
    const lines = printed.split("\n");
    for (const [name, why] of [
      ["a/mute", "the connect at line 7 has no outcome: no byte arrived for 300 ms"],
      ["a/unknown", "an operation is of no kind this runner makes: listen"],
      ["b/undescribed", "the call at line 7 has no outcome: the trace describes no bundle web-1.0"],
      ["b/unnamed", "the call at line 7 has no outcome: the ordinal 1 is named, not other"],
      ["b/misread", 'the call at line 7 has no outcome: the arguments read {"n":"a"}, not {"n":"b"}'],
    ] as const) {
      assert.ok(lines.includes(`${at(name)}: ${why}`), printed);
    }
    assert.ok(printed.includes(`${at("a/added")}: an operation connect does not hold the keys`), printed);
    assert.ok(printed.includes("4 servers started, 4 reaped"), printed);
    assert.ok(printed.includes("2 files of code generated, 0 calls made by it"), printed);
    for (const name of ["a/mute", "a/unknown", "a/added", "b/undescribed", "b/unnamed", "b/misread"]) {
      assert.ok(!existsSync(join(at(name), "observed-typescript.json")), name);
    }
    assert.ok(readdirSync(join(home.path, "pids")).every(gone), "the server is gone");
  } finally {
    child.kill("SIGKILL");
    await ended;
    await home.removed();
  }
});

test("a runner asked to end kills each server it started and removes its copies", async () => {
  const home = new Home();
  placed(home, { one: trace([CONNECT]), two: trace([CONNECT]) });
  const { child, ended } = started(home, "--jobs", "2");
  const pids = (): string[] => readdirSync(join(home.path, "pids"));
  try {
    await until(() => pids().length === 2, "two servers start");
    child.kill("SIGTERM");
    await ended;
    await until(() => pids().every(gone), "a server outlives the runner");
    const left = readdirSync(tmpdir()).filter((name) => name.startsWith(`adtb-ts-${child.pid}-`));
    assert.deepEqual(left, [], "the runner's directory is removed");
  } finally {
    child.kill("SIGKILL");
    await ended;
    for (const pid of pids()) if (!gone(pid)) process.kill(Number(pid), "SIGKILL");
    await home.removed();
  }
});
