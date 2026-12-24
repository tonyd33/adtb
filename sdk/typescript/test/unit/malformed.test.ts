import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { concat } from "../../src/bytes.ts";
import type { Client, ClientOptions } from "../../src/client.ts";
import { AdtbError, ConnectError, MalformedError, UnwrittenError } from "../../src/errors.ts";
import { Got, Sent } from "../../src/frames.ts";
import { Numbers, type Request } from "../../src/request.ts";
import type { Type } from "../../src/types.ts";
import { type Asked, END, TXN, against, challenge, frame, proof, ready } from "../fake.ts";
import { hex } from "../hex.ts";

const TABLE = new URL("../../../malformed.json", import.meta.url);
const SPECIFICATION = new URL("../../../../docs/spec/wire.md", import.meta.url);

/** What a server sends in one write in each of `phases`, and what a client then does. */
interface Row {
  readonly what: string;
  /** The section of the specification it rests on. */
  readonly section: string;
  readonly phases: readonly Phase[];
  readonly send: readonly string[];
  /** Whether the bytes break the protocol. */
  readonly malformed: boolean;
  readonly closes: boolean;
  /** Whether the outcome of the request open is known then, null when it is still open. */
  readonly settled: boolean | null;
  /** Whether only a client that knows the result's type can tell. */
  readonly typed?: true;
}

const NONE = new Uint8Array();
const TEXTS: Type = { kind: "set", element: { kind: "Text" } };
const SCRAM = { mechanism: "SCRAM-SHA-256", password: "p" } as const;

interface Way {
  /** Whether the bytes answer the Hello, or the response to a challenge. */
  readonly handshake?: "Hello" | "AuthResponse";
  /** The kind of the request open on stream 1, or of the Ping, when the bytes come. */
  readonly asked?: number;
  /** What the server sends for that request ahead of the bytes. */
  readonly before?: Uint8Array;
  /** Makes the request, one that carries a number when its kind may. */
  readonly ask?: (c: Client) => Request<unknown> | Promise<unknown>;
}

const numbers = (): Numbers => new Numbers(0n);
const PHASES = {
  peer: { handshake: "Hello" },
  scram: { handshake: "Hello" },
  answered: { handshake: "AuthResponse" },
  idle: {},
  Call: { asked: Sent.Call, ask: (c) => c.callRequest(numbers(), 1, NONE, TEXTS) },
  CallText: { asked: Sent.CallText, ask: (c) => c.textRequest(numbers(), "t") },
  described: {
    asked: Sent.CallText,
    before: frame(Got.ResultType, 1, hex("08 00")),
    ask: (c) => c.textRequest(numbers(), "t"),
  },
  Begin: { asked: Sent.Begin, ask: (c) => c.begin() },
  Commit: { asked: Sent.Commit, ask: (c) => c.commitRequest(numbers(), 42n) },
  Rollback: { asked: Sent.Rollback, ask: (c) => c.rollback(42n) },
  Ping: { asked: Sent.Ping, ask: (c) => c.ping() },
  Goodbye: { asked: Sent.Goodbye, ask: (c) => c.goodbye() },
} as const satisfies { readonly [phase: string]: Way };
type Phase = keyof typeof PHASES;

const KEYS = ["what", "section", "phases", "send", "malformed", "closes", "settled"];

/** Returns the frame `send` spells, `final` its server's proof of the password. */
function bytesOf(send: string, final: Uint8Array): Uint8Array {
  return concat(
    send.split(" ").map((token) => {
      if (token === "$final") return final;
      const [, pairs = "", times = "1"] = /^((?:[0-9a-f]{2})+)(?:\*([1-9][0-9]*))?$/.exec(token) ?? [];
      assert.ok(pairs !== "", `no bytes: ${token}`);
      return hex(pairs.repeat(Number(times)));
    }),
  );
}

/** As many bytes as every server-final message has. */
const UNPROVEN = new Uint8Array(46);

/** Returns the rows of the table, failing on one this runner does not know how to send. */
function rows(): readonly Row[] {
  const table = JSON.parse(readFileSync(TABLE, "utf8")) as { readonly rows: readonly Row[] };
  assert.deepEqual(Object.keys(table), ["rows"]);
  for (const row of table.rows) {
    const known = "typed" in row ? [...KEYS, "typed"] : KEYS;
    assert.deepEqual(Object.keys(row), known, row.what);
    assert.ok(row.phases.length > 0 && row.send.length > 0, row.what);
    for (const p of row.phases) assert.ok(Object.hasOwn(PHASES, p), `${row.what}: ${p}`);
    assert.ok([true, false].includes(row.malformed) && [true, false].includes(row.closes), row.what);
    assert.ok([true, false, null].includes(row.settled), row.what);
    assert.ok(row.closes || !row.malformed, row.what);
    for (const send of row.send) {
      assert.ok(!send.includes("$final") || row.phases.join() === "answered", row.what);
      const bytes = bytesOf(send, UNPROVEN);
      const length = new DataView(bytes.buffer).getUint32(0, true);
      assert.equal(bytes.length, 12 + length, `${row.what}: a whole frame`);
    }
  }
  return table.rows;
}

/** Assert that the connection of `c` has ended, for bytes that break the protocol or not. */
async function ended(c: Client, malformed: boolean, what: string): Promise<void> {
  const later: unknown = await c.ping().catch((e: unknown) => e);
  assert.ok(later instanceof UnwrittenError, `${what}: ${String(later)}`);
  assert.equal(later.cause instanceof MalformedError, malformed, `${what}: ${String(later.cause)}`);
}

async function run(row: Row, phase: Phase): Promise<void> {
  const what = `${row.what}, ${phase}`;
  const way: Way = PHASES[phase];
  let final: Uint8Array = UNPROVEN;
  const bytes = (): Uint8Array => concat(row.send.map((send) => bytesOf(send, final)));
  const options: Partial<ClientOptions> = {
    clientId: new Uint8Array(16).fill(7),
    maxFrame: 65536,
    timeoutMs: 5000,
    ...(phase === "scram" || phase === "answered" ? { auth: SCRAM } : {}),
  };
  const greeting = frame(Got.Ready, 0, ready());
  const hello = (asked: Asked): Uint8Array => {
    if (way.handshake === "Hello") return bytes();
    if (way.handshake === "AuthResponse") {
      final = proof(SCRAM.password, asked);
      return challenge(asked);
    }
    return way.asked === undefined ? concat([greeting, bytes()]) : greeting;
  };
  let sent = way.handshake !== "AuthResponse" && way.asked === undefined;
  const answer = (a: Asked): Uint8Array => {
    const due = way.handshake === "AuthResponse" ? Sent.AuthResponse : way.asked;
    if (a.kind !== due || sent) {
      return a.kind === Sent.Ping ? frame(Got.Pong, 0, a.body) : NONE;
    }
    sent = true;
    const last =
      a.kind === Sent.Ping
        ? frame(Got.Pong, 0, a.body)
        : a.kind === Sent.Begin
          ? frame(Got.TxnOpened, 1, TXN)
          : a.kind === Sent.AuthResponse
            ? NONE
            : frame(Got.End, 1, END);
    return concat([way.before ?? NONE, bytes(), row.settled === null ? last : NONE]);
  };
  await against(
    answer,
    async (client, closed) => {
      if (way.handshake !== undefined && row.closes) {
        const e: unknown = await client().catch((e: unknown) => e);
        assert.ok(e instanceof AdtbError, `${what}: connects`);
        assert.equal(e instanceof MalformedError, row.malformed, `${what}: ${String(e)}`);
        assert.ok(!(e instanceof ConnectError) || e.reason === "scram", `${what}: ${String(e)}`);
        await closed;
        return;
      }
      const c = await client();
      const request = way.ask?.(c);
      const reply = request !== undefined && "number" in request ? c.send(request) : request;
      const e: unknown = await reply?.then(
        () => undefined,
        (e: unknown) => e ?? new Error("nothing"),
      );
      if (request !== undefined && "number" in request) {
        const known = e === undefined || (e instanceof AdtbError && !e.unsettled);
        assert.equal(known, row.settled ?? true, `${what}: ${String(e)}`);
      }
      if (row.settled === null) assert.equal(e, undefined, what);
      if (phase === "Goodbye") assert.equal(e instanceof MalformedError, row.malformed, `${what}: ${String(e)}`);
      if (!row.closes) return c.ping();
      await ended(c, row.malformed, what);
      await closed;
    },
    hello,
    options,
  );
  assert.ok(sent, `${what}: the bytes went out`);
}

test("every row of the table of malformed input closes the connection or does not, as it states", async () => {
  const table = rows();
  let ran = 0;
  const failed: string[] = [];
  for (const row of table) {
    for (const phase of row.phases) {
      await run(row, phase).catch((e: unknown) => failed.push(String(e)));
      ran += 1;
    }
  }
  assert.deepEqual(failed, []);
  assert.ok(ran >= 1000, `${ran} runs`);
});

test("the table sends every kind of the specification in every phase and cites its sections", () => {
  const table = rows();
  const text = readFileSync(SPECIFICATION, "utf8");
  const kinds = [...text.matchAll(/^\| 0x([0-9A-F]{2}) \| [A-Z][A-Za-z]+ \| (?:client|server|either) \|/gm)];
  assert.ok(kinds.length >= 30, `${kinds.length} kinds`);
  const reached = new Set<string>();
  for (const row of table) {
    const heading = row.section.includes(".") ? `### ${row.section} ` : `## ${row.section}. `;
    const cited = row.section === "primitives" ? "\nByte layouts below use these primitives" : `\n${heading}`;
    assert.ok(text.includes(cited), `${row.what}: ${row.section}`);
    for (const send of row.send) {
      for (const phase of row.phases) reached.add(`${bytesOf(send, UNPROVEN)[8]} ${phase}`);
    }
  }
  const missing = kinds
    .map((k) => Number.parseInt(k[1] as string, 16))
    .flatMap((k) => Object.keys(PHASES).map((phase) => `${k} ${phase}`))
    .filter((pair) => !reached.has(pair));
  assert.deepEqual(missing, []);
});
