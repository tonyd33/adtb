// Replay each trace of the conformance corpus under `--traces DIR` through the client and the code
// generated from the trace's descriptors, each against a server `--adtb FILE` starts over a copy of its setup, and
// write `observed-typescript.json` beside it. With `--until FILE`, take each trace as it is put in
// place, until FILE exists. `--jobs N` bounds the traces replayed at once, `--reply-ms N` how
// long a client waits for the server's next byte, and `--slow-ms N` how long an operation takes whose
// trace does not say why it may take longer. At the end write `DIR/tsconfig.json`, by which
// `tsc -p DIR` checks all the generated code.

import { existsSync, readdirSync, writeFileSync } from "node:fs";
import { availableParallelism } from "node:os";
import { basename, join, resolve } from "node:path";
import { parseArgs } from "node:util";

import { removed } from "../scratch.ts";
import { Home } from "../served.ts";
import { Conns } from "./conns.ts";
import { type Generated, bundlesOf, checkable } from "./generated.ts";
import { type Op, type Trace, VERSION, readTrace } from "./trace.ts";

const TRACE = "trace.json";
const OBSERVED = "observed-typescript.json";

/** How long a server has to listen, and by default a client waits for its next byte. */
const PATIENCE_MS = 240_000;

/** By default the longest an operation takes of which its trace does not say why it may. */
const SLOW_MS = 60_000;

/** How long to wait before looking again for traces put in place. */
const LOOK_MS = 250;

const { values } = parseArgs({
  options: {
    traces: { type: "string" },
    adtb: { type: "string" },
    until: { type: "string" },
    jobs: { type: "string" },
    "reply-ms": { type: "string" },
    "slow-ms": { type: "string" },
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
const slowMs = count("slow-ms", SLOW_MS);

/** The servers, their sockets and the copies of the setups they serve. */
const home = new Home();
const messages = new Map<string, number>();
const problems: string[] = [];
/** The files of generated code. */
const code: string[] = [];
let [taken, replayed, ops, calls, longest] = [0, 0, 0, 0, 0];
/** Each operation that took longer than `slowMs`. */
const slow: string[] = [];

/** Returns the directory of each trace in place under `dir`. A name with a dot first holds none. */
function* placed(dir: string): Generator<string> {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (!entry.isDirectory() || entry.name.startsWith(".")) continue;
    const at = join(dir, entry.name);
    if (existsSync(join(at, TRACE))) yield at;
    else yield* placed(at);
  }
}

/** Replay the trace at `at` in a directory named `name`, leaving no observed file when it fails. */
async function replay(at: string, name: string): Promise<void> {
  removed(join(at, OBSERVED));
  const trace = readTrace(join(at, TRACE));
  const bundles = await bundlesOf(at);
  for (const name of bundles.keys()) code.push(join(at, "generated-typescript", `${name}.ts`));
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
      observed = await made(addresses[0] ?? "", trace, bundles);
    } finally {
      await stop();
    }
    writeFileSync(join(at, OBSERVED), JSON.stringify(observed));
    replayed += 1;
  } finally {
    removed(copy);
  }
}

/** Make the operations of `trace` on the server at `unix`. Returns the observed file. */
async function made(
  unix: string,
  trace: Trace,
  bundles: ReadonlyMap<string, Generated>,
): Promise<object> {
  const conns = new Conns({ unix }, trace, bundles, replyMs);
  const observed = [];
  try {
    for (const op of trace.ops) {
      ops += 1;
      const asked = performance.now();
      try {
        const made = await conns.made(op);
        if (op.observed) observed.push({ line: op.line, op: op.op, ...made });
      } catch (e) {
        throw new Error(`the ${op.op} at line ${op.line} has no outcome: ${said(e)}`, { cause: e });
      } finally {
        timed(trace, op, performance.now() - asked);
      }
    }
    await conns.left();
  } finally {
    conns.closed();
  }
  calls += conns.calls;
  for (const m of conns.sent) messages.set(m, (messages.get(m) ?? 0) + 1);
  return {
    format: "adtb-observed",
    version: VERSION,
    lang: "typescript",
    ops: observed,
    messages: [...conns.sent],
  };
}

/** Note that `op` of `trace` took `ms`, a problem when that is long and the trace says no reason. */
function timed(trace: Trace, op: Op, ms: number): void {
  const why = trace.slow[op.line];
  if (why === undefined) longest = Math.max(longest, ms);
  if (ms <= slowMs) return;
  const seconds = (ms / 1000).toFixed(1);
  const what = `${trace.case}: the ${op.op} at line ${op.line} took ${seconds} s: `;
  slow.push(what + String(why ?? "replay-slow.txt does not list it"));
  if (why === undefined) problems.push(slow.at(-1) as string);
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

checkable(traces, code.sort());
if (taken === 0) problems.push(`${basename(traces)} holds no trace`);
const counted = [...messages].sort().map(([name, n]) => `${name} ${n}`);
process.stdout.write(
  [
    `replay typescript: ${replayed} traces, ${ops} operations, the longest not listed ${Math.round(longest)} ms, ` +
      `${home.started} servers started, ` +
      `${home.reaped} reaped, ${jobs} at once, ${code.length} files of code generated, ` +
      `${calls} calls made by it`,
    `replay typescript: messages sent: ${counted.join(", ")}`,
    ...slow.sort().map((what) => `replay typescript: slow: ${what}`),
    ...problems.sort(),
    "",
  ].join("\n"),
);
if (problems.length > 0) process.exitCode = 1;
