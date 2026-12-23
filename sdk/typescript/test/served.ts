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

/** A fresh directory and the servers over the files in it, until `removed`. */
export class Home {
  readonly path = scratch();
  readonly #servers = new Set<ChildProcess>();
  readonly #atExit = (): void => {
    for (const server of this.#servers) server.kill("SIGKILL");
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

  /** Start `adtb serve ARGS` and return the address of each of its `listeners` in order. */
  async serve(args: readonly string[], listeners: number): Promise<string[]> {
    const child = spawn(given("ADTB_BIN"), ["serve", ...args], { stdio: ["ignore", "pipe", "pipe"] });
    this.#servers.add(child);
    let printed = "";
    let failed = "";
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        reject(new Error(`adtb serve prints no address within ${PATIENCE_MS} ms: ${failed}`));
      }, PATIENCE_MS);
      child.on("error", (e) => {
        clearTimeout(timer);
        this.#servers.delete(child);
        reject(e);
      });
      child.on("exit", () => {
        clearTimeout(timer);
        this.#servers.delete(child);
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
  }

  /** Stop and reap every server, then remove the directory. */
  async removed(): Promise<void> {
    await Promise.all([...this.#servers].map(stopped));
    assert.equal(this.#servers.size, 0, "every server started is reaped");
    removed(this.path);
    process.off("exit", this.#atExit);
    process.off("SIGINT", this.#interrupted);
    process.off("SIGTERM", this.#interrupted);
  }
}

/** Ask `server` to exit, kill it once it has not for a while, and wait until it is reaped. */
function stopped(server: ChildProcess): Promise<void> {
  return new Promise((resolve) => {
    const timer = setTimeout(() => server.kill("SIGKILL"), PATIENCE_MS);
    server.on("exit", () => {
      clearTimeout(timer);
      resolve();
    });
    server.kill("SIGTERM");
  });
}
