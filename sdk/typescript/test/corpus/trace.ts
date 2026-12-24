import { readFileSync } from "node:fs";

import { type Json as Members, arrayOf, decimalOf, keyed, textOf } from "../../src/types.ts";

/** The trace format version this runner reads. */
export const VERSION = 6;

/** What every operation states. */
interface Made {
  readonly line: number;
  readonly role: string;
  /** The bundle the connection binds, null for an ad hoc session. */
  readonly bundle: string | null;
  /** Whether the run in process observed an outcome, which a replay then states too. */
  readonly observed: boolean;
}

interface Bind {
  readonly bundle: string;
  readonly pins: string;
  readonly hash: string;
}

/** An operation this runner makes. */
export type Op = Made &
  (
    | { readonly op: "connect"; readonly bind: Bind | null }
    | { readonly op: "close" }
    | {
        readonly op: "text";
        readonly text: string;
        readonly txn: string | null;
        readonly request: bigint | null;
        readonly cancel: boolean;
      }
    | {
        readonly op: "begin";
        readonly txn: string;
        readonly readOnly: boolean;
        readonly deferrable: boolean;
      }
    | {
        readonly op: "call";
        /** Null for an ordinal its bundle lacks. */
        readonly name: string | null;
        readonly ordinal: number;
        /** The arguments' encodings in hexadecimal, null for a call of no arguments known. */
        readonly args: string | null;
        /** The value JSON of the arguments by name. */
        readonly argsValue: unknown;
        readonly txn: string | null;
        readonly request: bigint | null;
        readonly cancel: boolean;
      }
    | { readonly op: "commit" | "rollback"; readonly txn: string }
  );

export interface Trace {
  readonly case: string;
  readonly clientId: string;
  readonly passwords: { readonly [role: string]: unknown };
  /** The roles whose password the setup holds. */
  readonly setupRoles: readonly string[];
  /** The paths, under the trace's directory, of the bundle files the server deploys. */
  readonly deploy: readonly string[];
  readonly database: string;
  /** The open settings of the server, `NAME=VALUE`. */
  readonly settings: readonly string[];
  /** Why an operation may take long, by its line. */
  readonly slow: Members;
  readonly ops: readonly Op[];
}

function flag(json: unknown, what: string): boolean {
  if (typeof json !== "boolean") throw new Error(`${what} is no boolean`);
  return json;
}

function maybe(json: unknown, what: string): string | null {
  return json === null ? null : textOf(json, what);
}

/** Fail unless `json`, which this runner does not send, asks for nothing. */
function unasked(json: unknown, what: string): void {
  if (json !== null && !(Array.isArray(json) && json.length === 0)) {
    throw new Error(`an operation states ${what}, which this runner does not send`);
  }
}

function bindOf(json: unknown): Bind | null {
  if (json === null) return null;
  const bind = keyed(json, ["bundle", "pins", "hash"], "a bind");
  return {
    bundle: textOf(bind["bundle"], "a bind's bundle"),
    pins: textOf(bind["pins"], "a bind's pins"),
    hash: textOf(bind["hash"], "a bind's hash"),
  };
}

/** Returns how the call or text `o` is sent. */
function askedOf(o: Members): Pick<Op & { op: "text" }, "txn" | "request" | "cancel"> {
  const request = o["request"] === null ? null : decimalOf(o["request"], "a request number");
  const cancel = flag(o["cancel"], "cancel");
  if (cancel && request !== null) throw new Error("an operation states a request number and a Cancel");
  return { txn: maybe(o["txn"], "a transaction"), request, cancel };
}

/** Returns the operation `json` states, refusing a kind or a key this runner does not know. */
function opOf(json: unknown): Op {
  const all = (typeof json === "object" ? json : null) as Members | null;
  const kind = all?.["op"];
  const observed = all !== null && Object.hasOwn(all, "expected");
  const only = (...keys: string[]): Members => {
    const every = ["op", "line", "role", "bundle", ...(observed ? ["expected"] : []), ...keys];
    return keyed(json, every, `an operation ${String(kind)}`);
  };
  const made = (o: Members): Made => {
    const { line } = o;
    if (typeof line !== "number") throw new Error("a line is no number");
    return { line, role: textOf(o["role"], "a role"), bundle: maybe(o["bundle"], "a bundle"), observed };
  };
  switch (kind) {
    case "connect": {
      const o = only("bind");
      return { ...made(o), op: kind, bind: bindOf(o["bind"]) };
    }
    case "close":
      return { ...made(only()), op: kind };
    case "text": {
      const o = only("text", "params", "txn", "request", "cancel");
      unasked(o["params"], "parameters");
      return { ...made(o), op: kind, text: textOf(o["text"], "a text"), ...askedOf(o) };
    }
    case "call": {
      const o = only("name", "ordinal", "args", "args_value", "txn", "request", "cancel");
      const { ordinal } = o;
      if (typeof ordinal !== "number") throw new Error("an ordinal is no number");
      const [name, args] = [maybe(o["name"], "a call's name"), maybe(o["args"], "arguments")];
      return { ...made(o), op: kind, name, ordinal, args, argsValue: o["args_value"], ...askedOf(o) };
    }
    case "begin": {
      const o = only("txn", "read_only", "deferrable");
      const readOnly = flag(o["read_only"], "read_only");
      const deferrable = flag(o["deferrable"], "deferrable");
      return { ...made(o), op: kind, txn: textOf(o["txn"], "a transaction"), readOnly, deferrable };
    }
    case "commit": {
      const o = only("txn", "request", "durability");
      unasked(o["request"], "a request number");
      unasked(o["durability"], "a durability");
      return { ...made(o), op: kind, txn: textOf(o["txn"], "a transaction") };
    }
    case "rollback": {
      const o = only("txn");
      return { ...made(o), op: kind, txn: textOf(o["txn"], "a transaction") };
    }
    default:
      throw new Error(`an operation is of no kind this runner makes: ${String(kind)}`);
  }
}

/** Returns the trace the file at `path` holds, refusing one of another format or version. */
export function readTrace(path: string): Trace {
  const json = JSON.parse(readFileSync(path, "utf8"));
  if (json?.format !== "adtb-trace" || json.version !== VERSION) {
    throw new Error(`the trace is not adtb-trace version ${VERSION}`);
  }
  const all = keyed(
    json,
    [
      ...["format", "version", "case", "client_id", "passwords", "setup_roles", "deploy"],
      ...["database", "settings", "cut", "left_out", "typed", "slow", "ops"],
    ],
    "a trace",
  );
  const texts = (key: string): string[] => arrayOf(all[key], key, (j) => textOf(j, `one of ${key}`));
  const slow = all["slow"] as Members;
  for (const line of Object.keys(slow)) textOf(slow[line], "why an operation is slow");
  return {
    case: textOf(all["case"], "case"),
    slow,
    clientId: textOf(all["client_id"], "client_id"),
    passwords: all["passwords"] as Trace["passwords"],
    setupRoles: texts("setup_roles"),
    deploy: texts("deploy"),
    database: textOf(all["database"], "database"),
    settings: texts("settings"),
    ops: arrayOf(all["ops"], "ops", opOf),
  };
}
