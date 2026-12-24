import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { join } from "node:path";

import { removed, scratch } from "./scratch.ts";

/** How long a server has to print its addresses, and to exit once asked to. */
const PATIENCE_MS = 20_000;

/** Returns the variable `name` the `sdk` stage sets. */
export function given(name: string): string {
  const value = process.env[name];
  assert.ok(value !== undefined && value !== "", `${name} is not set`);
  return value;
}

/** Run `adtb ARGS` to its end and return its standard output. */
export function adtb(args: readonly string[], input = ""): string {
  const out = spawnSync(given("ADTB_BIN"), args, {
    input,
    encoding: "utf8",
    timeout: PATIENCE_MS,
    killSignal: "SIGKILL",
  });
  assert.equal(out.status, 0, `adtb ${args.join(" ")}: ${out.error ?? out.stderr}`);
  return out.stdout;
}

/** A server that listens. */
export interface Serving {
  /** The address of each listener, in the order of the options that name them. */
  readonly addresses: readonly string[];
  /** Stop and reap it. */
  stop(): Promise<void>;
}

export interface ServeOptions {
  /** The `adtb` binary, by default the one `ADTB_BIN` names. */
  readonly program?: string;
  readonly cwd?: string;
  /** How long it has to print its addresses. */
  readonly patienceMs?: number;
}

/** A fresh directory and every child started, until `removed`. */
export class Home {
  readonly path = scratch();
  /** The servers started and those reaped. */
  started = 0;
  reaped = 0;
  readonly #children = new Set<ChildProcess>();
  readonly #atExit = (): void => {
    for (const child of this.#children) child.kill("SIGKILL");
    removed(this.path);
  };
  readonly #interrupted = (): void => process.exit(1);

  constructor() {
    process.on("exit", this.#atExit);
    process.on("SIGINT", this.#interrupted);
    process.on("SIGTERM", this.#interrupted);
  }

  /** Write the file `name` and return its path. */
  file(name: string, text: string): string {
    const path = join(this.path, name);
    writeFileSync(path, text);
    return path;
  }

  /** Start `program ARGS`, held until it is reaped. */
  #spawned(program: string, args: readonly string[], cwd: string | undefined): ChildProcess {
    const stdio = ["ignore", "pipe", "pipe"] as const;
    const child = spawn(program, args, cwd === undefined ? { stdio } : { stdio, cwd });
    if (child.pid !== undefined) {
      this.#children.add(child);
      child.on("exit", () => this.#children.delete(child));
    }
    return child;
  }

  /** Run `program ARGS` to its end, failing unless it exits with 0. */
  async run(program: string, args: readonly string[]): Promise<void> {
    const child = this.#spawned(program, args, undefined);
    let failed = "";
    child.stderr.setEncoding("utf8").on("data", (text) => {
      failed += text;
    });
    return new Promise((resolve, reject) => {
      child.on("error", reject);
      child.on("close", () => {
        if (child.exitCode === 0) resolve();
        else reject(new Error(`${program} ${args.join(" ")} fails: ${failed}`));
      });
    });
  }

  /** Start `adtb serve ARGS` and wait until each of its `listeners` listens. */
  async serve(
    args: readonly string[],
    listeners: number,
    options: ServeOptions = {},
  ): Promise<Serving> {
    const { program = given("ADTB_BIN"), cwd, patienceMs = PATIENCE_MS } = options;
    const child = this.#spawned(program, ["serve", ...args], cwd);
    if (child.pid !== undefined) {
      this.started += 1;
      child.on("exit", () => {
        this.reaped += 1;
      });
    }
    let printed = "";
    let failed = "";
    const listening = new Promise<string[]>((resolve, reject) => {
      const timer = setTimeout(() => {
        reject(new Error(`adtb serve prints no address within ${patienceMs} ms: ${failed}`));
      }, patienceMs);
      child.on("error", (e) => {
        clearTimeout(timer);
        reject(e);
      });
      child.on("exit", () => {
        clearTimeout(timer);
        reject(new Error(`adtb serve exits: ${failed}`));
      });
      child.stderr.setEncoding("utf8").on("data", (text) => {
        failed += text;
      });
      child.stdout.setEncoding("utf8").on("data", (text) => {
        printed += text;
        const lines = printed.split("\n").slice(0, -1);
        if (lines.length < listeners) return;
        clearTimeout(timer);
        resolve(lines.map((line) => line.replace("listening on adt://", "")));
      });
    });
    const stop = (): Promise<void> => this.#stopped(child);
    try {
      return { addresses: await listening, stop };
    } catch (e) {
      await stop();
      throw e;
    }
  }

  /** Ask `child` to exit, kill it once it has not for a while, and wait until it is reaped. */
  #stopped(child: ChildProcess): Promise<void> {
    return new Promise((resolve) => {
      if (!this.#children.has(child)) return resolve();
      const timer = setTimeout(() => child.kill("SIGKILL"), PATIENCE_MS);
      child.on("exit", () => {
        clearTimeout(timer);
        resolve();
      });
      child.kill("SIGTERM");
    });
  }

  /** Stop and reap every child, then remove the directory. */
  async removed(): Promise<void> {
    await Promise.all([...this.#children].map((child) => this.#stopped(child)));
    assert.equal(this.reaped, this.started, "every server started is reaped");
    removed(this.path);
    process.off("exit", this.#atExit);
    process.off("SIGINT", this.#interrupted);
    process.off("SIGTERM", this.#interrupted);
  }
}
