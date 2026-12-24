import { written } from "../../src/bytes.ts";
import {
  type Address,
  AdtbError,
  type Bundle,
  Client,
  type ClientOptions,
  ConnectError,
  ConnectionError,
  type End,
  Numbers,
  RefusedError,
  ServerError,
  type TextResult,
} from "../../src/index.ts";
import { writeType } from "../../src/types.ts";
import { hex, shown } from "../hex.ts";
import { type Json, encoded, render } from "./render.ts";
import type { Op, Trace } from "./trace.ts";

type Key = string;

/** The outcome of an operation, as the run in process states it in a trace. */
type Outcome = Json;

/** What an operation the client could not make is observed as, which no list admits. */
function unrun(why: string): Outcome {
  return { unrun: why };
}

/** Returns whether the server answered nothing for as long as the client waits. */
function stalled(e: unknown): boolean {
  return (e instanceof ConnectionError || e instanceof ConnectError) && e.reason === "timeout";
}

/**
 * Returns the outcome of an operation that threw `e`. Throws `e` when the server gave no reply in
 * time, as nothing then says what the outcome is, and when it is no error of the client's.
 */
function refused(e: unknown): Outcome {
  if (!(e instanceof AdtbError) || stalled(e)) throw e;
  if (e instanceof ServerError) {
    return { failed: { value: shown(e.value), class: e.class, reason: e.reason } };
  }
  if (e instanceof RefusedError) return { unbound: e.reason };
  return unrun(`the request fails: ${e.message}`);
}

function done(items: readonly Json[], end: End): Outcome {
  const at = end.commit ?? end.snapshot;
  const position = at === undefined ? [] : [String(at.epoch), String(at.lsn)];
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
  readonly #address: Address;
  readonly #replyMs: number;
  readonly #trace: Trace;
  readonly #bundles: ReadonlyMap<string, Bundle>;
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
    bundles: ReadonlyMap<string, Bundle>,
    replyMs: number,
  ) {
    this.#address = address;
    this.#replyMs = replyMs;
    this.#trace = trace;
    this.#bundles = bundles;
    this.#proven = new Set(trace.setupRoles);
  }

  /** Make `op`. Returns its outcome, throwing when it has no reply in time. */
  async made(op: Op): Promise<Outcome> {
    const key = JSON.stringify([op.role, op.bundle]);
    switch (op.op) {
      case "connect":
        return this.#connect(key, op);
      case "close": {
        const client = this.#open.get(key);
        this.#open.delete(key);
        if (client !== undefined) await left(client);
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
      case "text": {
        if (op.txn === null) return this.#on(key, (client) => this.#text(client, op, undefined));
        const txn = this.#txns.get(op.txn);
        if (txn === undefined) return unrun(`no transaction ${op.txn} is open`);
        return this.#on(txn.key, (client) => this.#text(client, op, txn.id));
      }
      case "commit":
      case "rollback": {
        const txn = this.#txns.get(op.txn);
        this.#txns.delete(op.txn);
        if (txn === undefined) return unrun(`no transaction ${op.txn} is open`);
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
    if (client === undefined) return this.#failed.get(key) ?? unrun("no connection is open");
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
      if (e instanceof ServerError || e instanceof RefusedError) count();
      throw e;
    }
  }

  async #text(client: Client, op: Op & { op: "text" }, txn: bigint | undefined): Promise<Outcome> {
    const options = txn === undefined ? {} : { txn };
    const reply =
      op.request === null
        ? client.startText(op.text, [], options, op.cancel).reply
        : client.send(client.textRequest(new Numbers(op.request - 1n), op.text, [], options));
    const messages = [txn === undefined ? "CallText" : "CallText with txn"];
    const { results, end } = await this.#written(op.cancel ? [...messages, "Cancel"] : messages, reply);
    return done(results.map((r) => item(client, r)), end);
  }

  async #connect(key: Key, op: Op & { op: "connect" }): Promise<Outcome> {
    this.#open.get(key)?.close();
    this.#open.delete(key);
    this.#failed.delete(key);
    try {
      await this.#proved(op.role);
    } catch (e) {
      if (!(e instanceof AdtbError) || stalled(e)) throw e;
      return unrun(`the password of ${op.role} is not set: ${e.message}`);
    }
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

  #binding(bind: { bundle: string; pins: string; hash: string }): ClientOptions["binding"] & {} {
    const described = this.#bundles.get(bind.bundle);
    if (described === undefined) throw new Error(`the trace describes no bundle ${bind.bundle}`);
    const pins = { position: BigInt(bind.pins), hash: hex(bind.hash) };
    return { bundle: bind.bundle, pins, edition: described.edition };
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

/** Say Goodbye on `client`, whose connection may have ended before. */
async function left(client: Client): Promise<void> {
  try {
    await client.goodbye();
  } catch (e) {
    if (!(e instanceof AdtbError) || stalled(e)) throw e;
  }
}

/** Returns `result` as an outcome states it, each part made of what the client decoded. */
function item(client: Client, { type, ordered, rows }: TextResult): Json {
  const { codec } = client.edition;
  const described = (ordered: boolean): string =>
    shown(
      written((w) => {
        writeType(w, type);
        w.u8(ordered ? 1 : 0);
      }),
    );
  return {
    result_type: described(ordered),
    ordered,
    type: described(false),
    unread: null,
    rows: rows.map((row) => ({
      bytes: shown(encoded(codec, type, row)),
      value: render(codec, type, row),
    })),
  };
}
