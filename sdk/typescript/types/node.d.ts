// The parts of Node's API the SDK and its tests use, as Node 24 documents them.

declare class TextEncoder {
  encode(text: string): Uint8Array;
}

declare class TextDecoder {
  constructor(label: "utf-8", options: { fatal: boolean; ignoreBOM: boolean });
  decode(bytes: Uint8Array): string;
}

declare class URL {
  constructor(url: string, base?: string | URL);
  readonly pathname: string;
}

interface ImportMeta {
  readonly url: string;
}

declare class Buffer extends Uint8Array<ArrayBuffer> {
  static from(bytes: Uint8Array): Buffer;
  static from(text: string, encoding: "base64" | "hex"): Buffer;
  static concat(parts: readonly Uint8Array[]): Buffer;
  toString(encoding?: "base64" | "hex" | "utf8"): string;
}

interface Timeout {
  unref(): Timeout;
}

declare function setTimeout(run: () => void, ms: number): Timeout;
declare function setImmediate(run: () => void): void;
declare function clearTimeout(timer: Timeout | undefined): void;

declare const performance: { now(): number };

interface ErrorOptions {
  cause?: unknown;
}

declare const process: {
  readonly env: { readonly [name: string]: string | undefined };
  readonly pid: number;
  readonly execPath: string;
  exitCode: number | undefined;
  readonly stdout: { write(text: string): boolean };
  readonly stderr: { write(text: string): boolean };
  memoryUsage(): { readonly heapUsed: number; readonly arrayBuffers: number };
  exit(code: number): never;
  kill(pid: number, signal: "SIGKILL"): void;
  on(event: "exit" | "SIGINT" | "SIGTERM", run: () => void): void;
  off(event: "exit" | "SIGINT" | "SIGTERM", run: () => void): void;
};

declare module "node:net" {
  export class Socket {
    readonly destroyed: boolean;
    write(bytes: Uint8Array): boolean;
    destroy(): void;
    end(): void;
    on(event: "data", run: (chunk: Uint8Array) => void): this;
    on(event: "error", run: (error: Error) => void): this;
    on(event: "end" | "close", run: () => void): this;
    once(event: "connect" | "secureConnect", run: () => void): this;
  }
  export interface Server {
    listen(path: string, listening: () => void): this;
    close(closed: () => void): this;
  }
  export function connect(options: { path: string }): Socket;
  export function createServer(connected: (socket: Socket) => void): Server;
  export function isIP(text: string): 0 | 4 | 6;
}

declare module "node:tls" {
  import type { Socket } from "node:net";

  export interface PeerCertificate {
    readonly subjectaltname?: string;
  }
  export class TLSSocket extends Socket {
    readonly alpnProtocol: string | false | null;
    getPeerX509Certificate(): { readonly raw: Uint8Array } | undefined;
  }
  export interface ConnectionOptions {
    host: string;
    port: number;
    ca: string;
    servername?: string;
    cert?: string;
    key?: string;
    minVersion: "TLSv1.3";
    ALPNProtocols: string[];
    rejectUnauthorized: true;
    checkServerIdentity(host: string, cert: PeerCertificate): Error | undefined;
  }
  export function connect(options: ConnectionOptions): TLSSocket;
  export function checkServerIdentity(host: string, cert: PeerCertificate): Error | undefined;
}

declare module "node:crypto" {
  interface Hash {
    update(data: Uint8Array | string): this;
    digest(): Uint8Array;
  }
  export function createHash(name: "sha256" | "sha384" | "sha512"): Hash;
  export function createHmac(name: "sha256", key: Uint8Array): Hash;
  export function pbkdf2(
    password: string,
    salt: Uint8Array,
    iterations: number,
    length: number,
    hash: "sha256",
    done: (error: Error | null, key: Uint8Array) => void,
  ): void;
  export function pbkdf2Sync(
    password: string,
    salt: Uint8Array,
    iterations: number,
    length: number,
    hash: "sha256",
  ): Uint8Array;
  export function randomBytes(n: number): Uint8Array;
  export function timingSafeEqual(a: Uint8Array, b: Uint8Array): boolean;
}

declare module "node:fs" {
  export function readFileSync(path: string | URL, encoding: "utf8"): string;
  export function existsSync(path: string): boolean;
  export function readdirSync(path: string | URL): string[];
  export function readdirSync(
    path: string,
    options: { withFileTypes: true },
  ): { readonly name: string; isDirectory(): boolean }[];
  export function writeFileSync(path: string, text: string, options?: { mode: number }): void;
  export function mkdirSync(path: string, options: { recursive: true }): void;
  export function mkdtempSync(prefix: string): string;
  export function rmSync(path: string, options: { recursive: true; force: true }): void;
}

declare module "node:os" {
  export function tmpdir(): string;
  export function availableParallelism(): number;
  export function userInfo(): { readonly username: string };
}

declare module "node:path" {
  export function basename(path: string): string;
  export function join(...parts: string[]): string;
  export function resolve(path: string): string;
}

declare module "node:child_process" {
  interface Output {
    setEncoding(encoding: "utf8"): this;
    on(event: "data", run: (text: string) => void): this;
  }
  export interface ChildProcess {
    /** Undefined when the program did not start. */
    readonly pid: number | undefined;
    readonly exitCode: number | null;
    readonly signalCode: string | null;
    readonly stdout: Output;
    readonly stderr: Output;
    kill(signal: "SIGTERM" | "SIGKILL"): boolean;
    on(event: "exit" | "close", run: () => void): this;
    on(event: "error", run: (error: Error) => void): this;
  }
  export function spawn(
    program: string,
    args: readonly string[],
    options: {
      stdio: readonly ["ignore", "pipe", "pipe"];
      cwd?: string;
      env?: { readonly [name: string]: string | undefined };
    },
  ): ChildProcess;
  export function spawnSync(
    program: string,
    args: readonly string[],
    options: { input: string; encoding: "utf8"; timeout: number; killSignal: "SIGKILL" },
  ): {
    readonly status: number | null;
    readonly stdout: string;
    readonly stderr: string;
    readonly error?: Error;
  };
}

declare module "node:test" {
  export const mock: {
    readonly timers: {
      enable(options: { apis: readonly "setTimeout"[] }): void;
      tick(ms: number): void;
      reset(): void;
    };
  };
  export function test(name: string, run: () => void | Promise<void>): Promise<void>;
  export function before(run: () => void | Promise<void>): void;
  export function after(run: () => void | Promise<void>): void;
}

declare module "node:assert/strict" {
  const assert: {
    equal(actual: unknown, expected: unknown, message?: string): void;
    deepEqual(actual: unknown, expected: unknown, message?: string): void;
    ok(value: unknown, message?: string): asserts value;
    fail(message: string): never;
    throws(run: () => unknown, expected: object, message?: string): void;
    rejects(run: Promise<unknown>, expected: object, message?: string): Promise<void>;
  };
  export default assert;
}

declare module "node:util" {
  export function parseArgs(config: {
    options: { readonly [name: string]: { type: "string" } };
    allowPositionals?: boolean;
  }): {
    readonly values: { readonly [name: string]: string | undefined };
    readonly positionals: readonly string[];
  };
  export function isDeepStrictEqual(a: unknown, b: unknown): boolean;
  export function inspect(
    value: unknown,
    options?: { depth?: number | null; showHidden?: boolean },
  ): string;
}

declare module "node:v8" {
  export function setFlagsFromString(flags: string): void;
}

declare module "node:vm" {
  export function runInNewContext(code: string): unknown;
}
