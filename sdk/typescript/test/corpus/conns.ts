import { isDeepStrictEqual } from "node:util";

import { written } from "../../src/bytes.ts";
import {
  type Address,
  AdtbError,
  type Binding,
  type CallOptions,
  Client,
  EDITIONS,
  type ClientOptions,
  ConnectError,
  ConnectionError,
  EncodeError,
  type End,
  IncompleteError,
  MalformedError,
  Numbers,
  RefusedError,
  ServerError,
  type TextResult,
  type Type,
  type Value,
  version,
} from "../../src/index.ts";
import { edition } from "../../src/edition.ts";
import { writeType } from "../../src/types.ts";
import { hex, shown } from "../hex.ts";
import type { Generated } from "./generated.ts";
import { type Json, encoded, render } from "./render.ts";
import type { Op, Trace } from "./trace.ts";

type Key = string;

const UNIT: Type = { kind: "record", name: "", fields: [] };

/** The outcome of an operation, as the run in process states it in a trace. */
type Outcome = Json;

/** Returns whether the server answered nothing for as long as the client waits. */
function stalled(e: unknown): boolean {
  return (e instanceof ConnectionError || e instanceof ConnectError) && e.reason === "timeout";
}

/** Returns whether the server broke the protocol, which `e` or what caused it says. */
function broke(e: unknown): boolean {
  return e instanceof MalformedError || (e instanceof Error && broke(e.cause));
}

/** Returns the outcome of an operation that threw `e`. Throws `e` when it says of none. */
function refused(e: unknown): Outcome {
  if (e instanceof ServerError) {
    return { failed: { value: shown(e.value), class: e.class, reason: e.reason } };
  }
  if (e instanceof RefusedError) return { unbound: e.reason };
  if (e instanceof EncodeError) return "unsent";
  throw e;
}

function done(items: readonly Json[], end: End): Outcome {
  const at = end.commit ?? end.snapshot;
  const position = at === undefined ? [] : [at.epoch, at.lsn, at.history].map(String);
  return {
    done: {
      items,
      completion:
        at === undefined ? "neither" : end.commit === undefined ? { read: position } : { commit: position },
      attempts: Number(end.attempts),
    },
  };
}

/** The connections of one replay by role and bundle, and its open transactions by name. */
export class Conns {
  /** The messages written, by the names of the parity table. */
  readonly sent = new Set<string>();
  /** The calls made by generated code. */
  calls = 0;
  readonly #address: Address;
  readonly #replyMs: number;
  readonly #trace: Trace;
  readonly #bundles: ReadonlyMap<string, Generated>;
  readonly #open = new Map<Key, Client>();
  /** The outcome of each connect that failed. */
  readonly #failed = new Map<Key, Outcome>();
  readonly #txns = new Map<string, { readonly id: bigint; readonly key: Key }>();
  /** The roles whose password is set. */
  readonly #proven: Set<string>;

  /** The clients wait `replyMs` for the server's next byte. */
  constructor(
    address: Address,
    trace: Trace,
    bundles: ReadonlyMap<string, Generated>,
    replyMs: number,
  ) {
    this.#address = address;
    this.#replyMs = replyMs;
    this.#trace = trace;
    this.#bundles = bundles;
    this.#proven = new Set(trace.setupRoles);
  }

  /**
   * Make `op`. Returns its outcome and, of a call, the encoding of the arguments sent. Throws when
   * it has no reply in time and when generated code reads its arguments otherwise than it states.
   */
  async made(op: Op): Promise<{ readonly outcome: Outcome; readonly args?: string | null }> {
    if (op.op !== "call") return { outcome: await this.#made(op) };
    const { args, make } = this.#called(op);
    return { args, outcome: await this.#inTxn(op, make) };
  }

  async #made(op: Exclude<Op, { op: "call" }>): Promise<Outcome> {
    const key = JSON.stringify([op.role, op.bundle]);
    switch (op.op) {
      case "connect":
        return this.#connect(key, op);
      case "close": {
        await this.#leave(key);
        return "bound";
      }
      case "begin":
        return this.#on(key, async (client) => {
          const { readOnly, deferrable } = op;
          const message = op.bundle === null ? "Begin in an ad hoc session" : "Begin";
          const id = await this.#written([message], client.begin({ readOnly, deferrable }));
          this.#txns.set(op.txn, { id, key });
          return "opened";
        });
      case "text":
        return this.#inTxn(op, (client, options) => this.#text(client, op, options));
      case "commit":
      case "rollback": {
        const txn = this.#txns.get(op.txn);
        this.#txns.delete(op.txn);
        if (txn === undefined) throw new Error(`no transaction ${op.txn} is open`);
        return this.#on(txn.key, async (client) => {
          const [message, end] =
            op.op === "commit"
              ? ["Commit", client.commit(txn.id)]
              : ["Rollback", client.rollback(txn.id)];
          return done([], await this.#written([message], end));
        });
      }
    }
  }

  /** Say Goodbye on the connection `key`, if it is open. */
  async #leave(key: Key): Promise<void> {
    const client = this.#open.get(key);
    this.#open.delete(key);
    if (client !== undefined) await left(client);
  }

  /** Say Goodbye on every connection open. */
  async left(): Promise<void> {
    for (const client of this.#open.values()) await left(client);
    this.#open.clear();
  }

  /** Close every connection open. */
  closed(): void {
    for (const client of this.#open.values()) client.close();
    this.#open.clear();
  }

  /** Returns the outcome of `run` on the connection `key`, or that of the connect that failed. */
  async #on(key: Key, run: (client: Client) => Promise<Outcome>): Promise<Outcome> {
    const client = this.#open.get(key);
    if (client === undefined) {
      const failed = this.#failed.get(key);
      if (failed === undefined) throw new Error("no connection is open");
      return failed;
    }
    try {
      return await run(client);
    } catch (e) {
      return refused(e);
    }
  }

  /** Wait for `reply`, counting `messages` once the server answers what they make up. */
  async #written<T>(messages: readonly string[], reply: Promise<T>): Promise<T> {
    const count = (): void => messages.forEach((m) => this.sent.add(m));
    try {
      const got = await reply;
      count();
      return got;
    } catch (e) {
      const kinds = [ServerError, RefusedError, IncompleteError];
      if (kinds.some((kind) => e instanceof kind)) count();
      throw e;
    }
  }

  /** Returns the outcome of `run` on the connection of `op`, given the transaction it names. */
  async #inTxn(
    op: Op & { op: "text" | "call" },
    run: (client: Client, options: CallOptions) => Promise<Outcome>,
  ): Promise<Outcome> {
    if (op.txn === null) {
      return this.#on(JSON.stringify([op.role, op.bundle]), (client) => run(client, {}));
    }
    const txn = this.#txns.get(op.txn);
    if (txn === undefined) throw new Error(`no transaction ${op.txn} is open`);
    return this.#on(txn.key, (client) => run(client, { txn: txn.id }));
  }

  /** Returns the encoding of the arguments of `op` and what makes it with them. */
  #called(op: Op & { op: "call" }): {
    readonly args: string | null;
    readonly make: (client: Client, options: CallOptions) => Promise<Outcome>;
  } {
    const messages = [op.txn === null ? "Call" : "Call with txn", ...(op.cancel ? ["Cancel"] : [])];
    const found = this.#bundle(op.bundle ?? "").calls.get(op.ordinal);
    if (found?.stated.name !== (op.name ?? undefined)) {
      throw new Error(`the ordinal ${op.ordinal} is ${found?.stated.name}, not ${op.name}`);
    }
    if (found === undefined) {
      // No code is generated for a call its bundle lacks, which the server is to refuse.
      const unknown = async (client: Client, options: CallOptions): Promise<Outcome> => {
        const sent = hex(op.args ?? "");
        const { reply } = client.startCall(op.ordinal, sent, UNIT, options, op.cancel);
        await this.#written(messages, reply);
        throw new Error("a call its bundle lacks is answered");
      };
      return { args: op.args, make: unknown };
    }
    const { stated, callable } = found;
    const codec = edition(callable.binding.edition)?.codec;
    if (codec === undefined) throw new Error("the generated code is of an unknown edition");
    const args = callable.args.decode(hex(op.args ?? ""));
    const params: Type = { kind: "record", name: "", fields: stated.params };
    const read = render(codec, params, args as Value);
    if (!isDeepStrictEqual(read, op.argsValue)) {
      throw new Error(`the arguments read ${JSON.stringify(read)}, not ${JSON.stringify(op.argsValue)}`);
    }
    const make = async (client: Client, options: CallOptions): Promise<Outcome> => {
      this.calls += 1;
      const reply = op.cancel
        ? client.start(callable, args, options, true).reply
        : op.request === null
          ? callable(client, args, options)
          : client.send(client.request(new Numbers(op.request - 1n), callable, args, options));
      const element = (type: Type): Type => (type.kind === "set" ? type.element : type);
      const own = element(callable.result.type);
      const item = (rows: readonly Value[]): Json => ({
        ...{ result_type: null, ordered: null, type: described(own, false), unread: null },
        rows: rowsOf(client, own, element(stated.result), rows),
      });
      try {
        const { value, end } = await this.#written(messages, reply);
        return done([item((stated.result.kind === "set" ? value : [value]) as Value[])], end);
      } catch (e) {
        if (e instanceof IncompleteError) return done([item(e.rows)], e.end);
        throw e;
      }
    };
    return { args: shown(callable.args.encode(args)), make };
  }

  #bundle(name: string): Generated {
    const found = this.#bundles.get(name);
    if (found === undefined) throw new Error(`the trace describes no bundle ${name}`);
    return found;
  }

  async #text(client: Client, op: Op & { op: "text" }, options: CallOptions): Promise<Outcome> {
    const reply =
      op.request === null
        ? client.startText(op.text, [], options, op.cancel).reply
        : client.send(client.textRequest(new Numbers(op.request - 1n), op.text, [], options));
    const messages = [op.txn === null ? "CallText" : "CallText with txn"];
    const { results, end } = await this.#written(op.cancel ? [...messages, "Cancel"] : messages, reply);
    return done(results.map((r) => item(client, r)), end);
  }

  async #connect(key: Key, op: Op & { op: "connect" }): Promise<Outcome> {
    await this.#leave(key);
    this.#failed.delete(key);
    await this.#proved(op.role);
    try {
      const options = this.#options(op.role);
      const connected =
        op.bind === null
          ? Client.connect(options)
          : this.#written(["Hello binding"], Client.connect({ ...options, binding: this.#binding(op.bind) }));
      this.#open.set(key, await connected);
      return "bound";
    } catch (e) {
      const out = refused(e);
      this.#failed.set(key, out);
      return out;
    }
  }

  /**
   * Returns the generated binding of the bundle `bind` names, which is to be at its version, or what
   * `bind` states of a bundle no server has, for which nothing is generated.
   */
  #binding(bind: { bundle: string; pins: string; hash: string }): Binding {
    const found = this.#bundles.get(bind.bundle);
    if (found === undefined) {
      const pins = version(BigInt(bind.pins), bind.hash);
      return { bundle: bind.bundle, pins, edition: EDITIONS.at(-1)?.name ?? "" };
    }
    const { binding } = found;
    const { position, hash } = binding.pins;
    if (String(position) !== bind.pins || shown(hash) !== bind.hash) {
      throw new Error(`the generated code binds ${bind.bundle} at another version than the trace`);
    }
    return binding;
  }

  #options(role: string): ClientOptions {
    return {
      address: this.#address,
      role,
      auth: { mechanism: "SCRAM-SHA-256", password: this.#password(role) },
      clientId: hex(this.#trace.clientId),
      timeoutMs: this.#replyMs,
    };
  }

  #password(role: string): string {
    const password = this.#trace.passwords[role];
    if (typeof password !== "string") throw new Error(`the trace states no password of ${role}`);
    return password;
  }

  /** Set the password of `role`, unless the setup holds it, as the schema owner. */
  async #proved(role: string): Promise<void> {
    if (this.#proven.has(role)) return;
    const owner = await Client.connect(this.#options("owner"));
    try {
      const value = this.#password(role);
      await owner.text(`alter role ${role} password p`, [{ name: "p", type: { kind: "Text" }, value }]);
      await left(owner);
    } finally {
      owner.close();
    }
    this.#proven.add(role);
  }
}

/**
 * Say Goodbye on `client`, whose connection the server may have ended before. Throws when the server
 * broke the protocol, before the Goodbye or after, and when it does not close the connection.
 */
async function left(client: Client): Promise<void> {
  try {
    await client.goodbye();
  } catch (e) {
    if (!(e instanceof AdtbError) || stalled(e) || broke(e)) throw e;
  }
}

/** Returns the body of a ResultType of `type` in hexadecimal. */
function described(type: Type, ordered: boolean): string {
  return shown(
    written((w) => {
      writeType(w, type);
      w.u8(ordered ? 1 : 0);
    }),
  );
}

/** Returns `rows` as an outcome states them, encoded as `type` and rendered as `stated`. */
function rowsOf(client: Client, type: Type, stated: Type, rows: readonly Value[]): Json {
  const { codec } = client.edition;
  return rows.map((row) => ({
    bytes: shown(encoded(codec, type, row)),
    value: render(codec, stated, row),
  }));
}

/** Returns `result` as an outcome states it, each part made of what the client decoded. */
function item(client: Client, { type, ordered, rows }: TextResult): Json {
  return {
    ...{ result_type: described(type, ordered), ordered, type: described(type, false), unread: null },
    rows: rowsOf(client, type, type, rows),
  };
}
