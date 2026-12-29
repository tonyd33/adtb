import assert from "node:assert/strict";
import { join } from "node:path";
import { test } from "node:test";
import { inspect } from "node:util";

import { Client, type ClientOptions } from "../../src/client.ts";
import { Edition } from "../../src/edition.ts";
import { AdtbError, DescriptorError, EncodeError } from "../../src/errors.ts";
import { Numbers } from "../../src/request.ts";
import { type Type, typeOfJson } from "../../src/types.ts";
import { type Value, Decimal, Instant, Some, ZonedDateTime, DateTime } from "../../src/value.ts";
import { against } from "../fake.ts";
import { removed, scratch } from "../scratch.ts";

/** What a caller passes and no error may hold, as text, as a number and as a bigint. */
const WORD = "hunter2";
const DIGITS = "86420975";
/** The word in text that is not in NFC. */
const SPLIT = `café-${WORD}`;

/** Values of no type below, or of one alone, each holding what no error may. */
const HELD: readonly unknown[] = [
  WORD,
  SPLIT,
  `\ud800${WORD}`,
  Number(DIGITS),
  -Number(DIGITS) - 0.5,
  BigInt(DIGITS) << 128n,
  [WORD, WORD],
  [SPLIT],
  { [WORD]: WORD },
  { $ctor: WORD, value: SPLIT },
  Object.assign(Object.create(null), { a: WORD }),
  new Some<Value>(SPLIT),
  new Decimal(BigInt(DIGITS), Number(DIGITS)),
  new Instant(WORD as unknown as bigint),
  new ZonedDateTime(new DateTime(1n), SPLIT, 0),
  Symbol(WORD),
];

const TEXT: Type = { kind: "Text" };
const TYPES: readonly Type[] = [
  ...(
    ["I8", "I16", "I32", "I64", "F32", "F64", "Text", "Bytes", "SortKey", "Uuid", "Instant"] as const
  ).map((kind) => ({ kind })),
  ...(["Date", "Time", "DateTime", "ZonedDateTime", "Duration", "Period"] as const).map((kind) => ({
    kind,
  })),
  { kind: "Decimal", scale: 2 },
  { kind: "record", name: "", fields: [] },
  { kind: "record", name: "R", fields: [{ name: "a", type: { kind: "I8" } }] },
  { kind: "sum", name: "S", ctors: [1n, 2n].map((tag) => ({ tag, name: `C${tag}`, fields: [] })) },
  {
    kind: "sum",
    name: "Named",
    ctors: [
      { tag: 1024n, name: "A", fields: [{ name: "value", type: TEXT }] },
      { tag: 1025n, name: "B", fields: [] },
    ],
  },
  { kind: "sum", name: "prelude::Bool", ctors: [1n, 2n].map((tag) => ({ tag, name: `B${tag}`, fields: [] })) },
  { kind: "set", element: TEXT },
  { kind: "key", relation: "r", ctors: [], value: { kind: "I64" } },
  { kind: "newtype", name: "N", inner: { kind: "Bytes" } },
];

/** Assert that `e` is of this client and that nothing of it, its causes included, holds what was passed. */
function silent(e: unknown, what: string): void {
  assert.ok(e instanceof AdtbError, `${what}: ${inspect(e)}`);
  const all = inspect(e, { depth: null, showHidden: true });
  assert.ok(!all.includes(WORD) && !all.includes(DIGITS.slice(0, 5)), `${what}: ${all}`);
}

async function failure(run: () => unknown): Promise<unknown> {
  try {
    await run();
  } catch (e) {
    return e;
  }
  return undefined;
}

test("no error holds a value of a parameter, whatever its type", async () => {
  await against(
    () => new Uint8Array(),
    async (client) => {
      const c = await client();
      let refused = 0;
      for (const type of TYPES) {
        for (const value of HELD) {
          const what = `${type.kind} given ${inspect(value)}`;
          const e = await failure(() => c.encode(type, value as Value));
          if (e === undefined) continue;
          silent(e, what);
          assert.ok(e instanceof EncodeError, what);
          refused += 1;
        }
      }
      assert.ok(refused >= TYPES.length * (HELD.length - 3), `${refused} values refused`);
    },
  );
});

test("no error holds a text, an option or a number a request was given", async () => {
  const p = { name: "p", type: TEXT, value: "a" };
  await against(
    () => new Uint8Array(),
    async (client) => {
      const c = await client();
      const given = (value: unknown): readonly (readonly [string, () => unknown])[] => {
        const v = value as never;
        return [
          ["the text", () => c.text(v)],
          ["a parameter's name", () => c.text("t", [{ ...p, name: v }])],
          ["a parameter's value", () => c.text("t", [{ ...p, type: { kind: "I8" }, value: v }])],
          ["a type's name", () => c.text("t", [{ ...p, type: { kind: "newtype", name: v, inner: TEXT } }])],
          ["a type's scale", () => c.text("t", [{ ...p, type: { kind: "Decimal", scale: v } }])],
          ["an ordinal", () => c.call(v, new Uint8Array(), TEXT)],
          ["the arguments", () => c.call(1, v, TEXT)],
          ["retry", () => c.call(1, new Uint8Array(), TEXT, { retry: v })],
          ["retry of a text", () => c.text("t", [], { retry: v } as never)],
          ["trace", () => c.text("t", [], { trace: v })],
          ["txn", () => c.text("t", [], { txn: v })],
          ["assert", () => c.text("t", [], { assert: v })],
          ["durability", () => c.text("t", [], { durability: v })],
          ["after", () => c.text("t", [], { after: { epoch: v, lsn: 1n, history: 1n } })],
          ["priority", () => c.begin({ priority: v })],
          ["deadline", () => c.begin({ deadline: new Instant(v) })],
          ["limit", () => c.begin({ limit: { micros: v } as never })],
          ["a transaction", () => c.commit(v)],
          ["a transaction rolled back", () => c.rollback(v)],
          ["the attempts", () => c.transact({ attempts: v }, () => Promise.resolve())],
          ["the last number", () => new Numbers(v).draw()],
        ];
      };
      // A text, a name and a trace may be any text in NFC, so only the values below are refused by all.
      for (const value of [SPLIT, `\ud800${WORD}`, -Number(DIGITS) - 0.5, [WORD], { [WORD]: WORD }]) {
        for (const [what, run] of given(value)) {
          silent(await failure(run), `${what} given ${inspect(value)}`);
        }
      }
    },
    undefined,
    { clientId: new Uint8Array(16).fill(7) },
  );
});

test("no error holds an option a connection was asked for with", async () => {
  const directory = scratch();
  try {
    const good: ClientOptions = {
      address: { unix: join(directory, WORD) },
      role: "web",
      auth: { mechanism: "peer" },
    };
    const tcp = { host: "127.0.0.1", port: 1 };
    const pem = "-----BEGIN CERTIFICATE-----";
    const binding = {
      bundle: "web-1.0",
      pins: { position: 1n, hash: new Uint8Array(32) },
      edition: "2026-10",
    };
    const cases: readonly (readonly [string, object])[] = [
      ["a socket that is not there", {}],
      ["the address", { address: WORD }],
      ["the port", { address: { ...tcp, port: WORD, tls: { ca: pem } } }],
      ["the port's range", { address: { ...tcp, port: Number(DIGITS), tls: { ca: pem } } }],
      ["the authorities", { address: { ...tcp, tls: { ca: WORD } } }],
      ["the authorities' PEM", { address: { ...tcp, tls: { ca: `${pem}\n${WORD}` } } }],
      [
        "the client's key",
        { address: { ...tcp, tls: { ca: pem, identity: { cert: WORD, key: WORD } } } },
      ],
      ["maxFrame", { maxFrame: Number(DIGITS) - 0.5 }],
      ["credit", { credit: WORD }],
      ["timeoutMs", { timeoutMs: DIGITS }],
      ["the client id", { clientId: WORD }],
      ["the edition", { edition: WORD }],
      ["the binding's edition", { binding: { ...binding, edition: WORD } }],
    ];
    for (const [what, options] of cases) {
      const asked = { ...good, ...options } as ClientOptions;
      silent(await failure(() => Client.connect(asked)), what);
    }
    await against(
      () => new Uint8Array(),
      async (client) => silent(await failure(client), "the role"),
      undefined,
      { role: SPLIT },
    );
    await against(
      () => new Uint8Array(),
      async (client) => silent(await failure(client), "the bundle"),
      undefined,
      { binding: { ...binding, bundle: SPLIT } },
    );
  } finally {
    removed(directory);
  }
});

test("no error holds what a descriptor was given as", async () => {
  const texts = [WORD, `{"version":"${WORD}"}`, `{"version":2,"${WORD}":"${WORD}"}`];
  for (const text of texts) {
    const e = await failure(() => new Edition(text));
    assert.ok(e instanceof DescriptorError);
    silent(e, text);
  }
  const types = [
    WORD,
    { kind: WORD },
    { kind: "I8", [WORD]: 1 },
    { kind: "Decimal", scale: WORD },
    { kind: "key", relation: "r", ctors: [WORD], value: { kind: "I8" } },
    { kind: "record", name: "", fields: [WORD, WORD].map((name) => ({ name, type: { kind: "I8" } })) },
  ];
  for (const type of types) {
    const e = await failure(() => typeOfJson(type));
    assert.ok(e instanceof DescriptorError);
    silent(e, JSON.stringify(type));
  }
});

test("a refused text says which parameter holds it, where in it and why", async () => {
  await against(
    () => new Uint8Array(),
    async (client) => {
      const c = await client();
      const given = (type: Type, value: Value): Promise<unknown> =>
        c.text("alter role web password p", [{ name: "p", type, value }]);
      const deep: Type = {
        kind: "record",
        name: "R",
        fields: [{ name: "all", type: { kind: "set", element: TEXT } }],
      };
      const cases = [
        [given(TEXT, SPLIT), "the parameter p: a text is not in NFC at offset 3"],
        [given(TEXT, "ab\ud800c"), "the parameter p: a text holds half a surrogate pair at offset 2"],
        [
          given(deep, { all: ["b", SPLIT] }),
          "the parameter p: the field all: the element 1: a text is not in NFC at offset 3",
        ],
        [c.text(`ab ${SPLIT}`), "the text: a text is not in NFC at offset 6"],
      ] as const;
      for (const [run, message] of cases) {
        await assert.rejects(run, { name: "EncodeError", message });
      }
    },
  );
});
