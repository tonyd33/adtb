// Replay each trace of the conformance corpus under `--traces DIR` that needs no generated code
// through the client, each against a server `--adtb FILE` starts over a copy of its setup, and
// write `observed-typescript.json` beside it. With `--until FILE`, take each trace as it is put in
// place, until FILE exists. `--jobs N` bounds the traces replayed at once, and `--reply-ms N` how
// long a client waits for the server's next byte.

import { existsSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { availableParallelism } from "node:os";
import { basename, join, resolve } from "node:path";
import { parseArgs } from "node:util";

import { type Bundle, readBundle } from "../../src/index.ts";
import { removed } from "../scratch.ts";
import { Home } from "../served.ts";
import { Conns } from "./conns.ts";
import { type Trace, VERSION, readTrace } from "./trace.ts";

const TRACE = "trace.json";
const OBSERVED = "observed-typescript.json";

/** How long a server has to listen, and by default a client waits for its next byte. */
const PATIENCE_MS = 240_000;

/** How long to wait before looking again for traces put in place. */
const LOOK_MS = 250;

const { values } = parseArgs({
  options: {
    traces: { type: "string" },
    adtb: { type: "string" },
    until: { type: "string" },
    jobs: { type: "string" },
    "reply-ms": { type: "string" },
  },
});

function option(name: string): string {
  const value = values[name];
  if (value === undefined) throw new Error(`--${name} is not given`);
  return resolve(value);
}

function count(name: string, otherwise: number): number {
  const n = Number(values[name] ?? otherwise);
  if (!Number.isInteger(n) || n < 1) throw new Error(`--${name} is no positive integer`);
  return n;
}

const [traces, adtb] = [option("traces"), option("adtb")];
const until = values["until"];
const jobs = count("jobs", availableParallelism());
const replyMs = count("reply-ms", PATIENCE_MS);

/** The servers, their sockets and the copies of the setups they serve. */
const home = new Home();
const messages = new Map<string, number>();
const problems: string[] = [];
let [taken, replayed, generated, descriptors, ops] = [0, 0, 0, 0, 0];

/** Returns the directory of each trace in place under `dir`. A name with a dot first holds none. */
function* placed(dir: string): Generator<string> {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (!entry.isDirectory() || entry.name.startsWith(".")) continue;
    const at = join(dir, entry.name);
    if (existsSync(join(at, TRACE))) yield at;
    else yield* placed(at);
  }
}

/** Returns the bundles whose descriptors the trace at `at` holds, by name. */
function bundlesOf(at: string): Map<string, Bundle> {
  const dir = join(at, "bundles");
  const out = new Map<string, Bundle>();
  for (const file of existsSync(dir) ? readdirSync(dir) : []) {
    const bundle = readBundle(readFileSync(join(dir, file), "utf8"));
    if (file !== `${bundle.name}.json`) throw new Error(`${file} describes ${bundle.name}`);
    out.set(bundle.name, bundle);
    descriptors += 1;
  }
  return out;
}

/** Replay the trace at `at` in a directory named `name`, leaving no observed file when it fails. */
async function replay(at: string, name: string): Promise<void> {
  removed(join(at, OBSERVED));
  const bundles = bundlesOf(at);
  const trace = readTrace(join(at, TRACE));
  if (trace.ops === "generated") {
    generated += 1;
    return;
  }
  const copy = join(home.path, name);
  try {
    await home.run("cp", [
      ...["--recursive", "--sparse=auto", "--no-target-directory"],
      ...[join(at, "setup"), copy],
    ]);
    const args = [
      ...[join(copy, trace.database), "--only-asked", "--unix", join(copy, "serve.sock")],
      ...trace.deploy.flatMap((file) => ["--bundle", join(at, file)]),
      ...trace.settings.flatMap((setting) => ["--option", setting]),
    ];
    const serving = { program: adtb, cwd: copy, patienceMs: PATIENCE_MS };
    const { addresses, stop } = await home.serve(args, 1, serving);
    let observed;
    try {
      observed = await made(addresses[0] ?? "", trace, trace.ops, bundles);
    } finally {
      await stop();
    }
    writeFileSync(join(at, OBSERVED), JSON.stringify(observed));
    replayed += 1;
  } finally {
    removed(copy);
  }
}

/** Make `all`, the operations of `trace`, on the server at `unix`. Returns the observed file. */
async function made(
  unix: string,
  trace: Trace,
  all: Exclude<Trace["ops"], "generated">,
  bundles: ReadonlyMap<string, Bundle>,
): Promise<object> {
  const conns = new Conns({ unix }, trace, bundles, replyMs);
  const observed = [];
  try {
    for (const op of all) {
      ops += 1;
      try {
        const outcome = await conns.made(op);
        if (op.observed) observed.push({ line: op.line, op: op.op, outcome });
      } catch (e) {
        throw new Error(`the ${op.op} at line ${op.line} has no outcome: ${said(e)}`, { cause: e });
      }
    }
    await conns.left();
  } finally {
    conns.closed();
  }
  for (const m of conns.sent) messages.set(m, (messages.get(m) ?? 0) + 1);
  return {
    format: "adtb-observed",
    version: VERSION,
    lang: "typescript",
    ops: observed,
    messages: [...conns.sent],
  };
}

function said(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

const seen = new Set<string>();
const running = new Set<Promise<void>>();
try {
  for (;;) {
    // Read before the look below, which then sees every trace put in place before the file.
    const last = until === undefined || existsSync(until);
    for (const at of placed(traces)) {
      if (seen.has(at)) continue;
      seen.add(at);
      taken += 1;
      const run = replay(at, String(taken)).catch((e: unknown) => {
        problems.push(`${at}: ${said(e)}`);
      });
      const held = run.then(() => void running.delete(held));
      running.add(held);
      if (running.size >= jobs) await Promise.race(running);
    }
    if (last) break;
    await new Promise<void>((done) => setTimeout(done, LOOK_MS));
  }
} finally {
  await Promise.all(running);
  await home.removed();
}

if (taken === 0) problems.push(`${basename(traces)} holds no trace`);
const counted = [...messages].sort().map(([name, n]) => `${name} ${n}`);
process.stdout.write(
  [
    `replay typescript: ${replayed} traces, ${ops} operations, ${home.started} servers started, ` +
      `${home.reaped} reaped, ${jobs} at once, ${generated} traces left out for generated code, ` +
      `${descriptors} descriptors read`,
    `replay typescript: messages sent: ${counted.join(", ")}`,
    ...problems.sort(),
    "",
  ].join("\n"),
);
if (problems.length > 0) process.exitCode = 1;
