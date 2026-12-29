import assert from "node:assert/strict";
import { join } from "node:path";
import { test } from "node:test";

import { concat } from "../../src/bytes.ts";
import type { Client } from "../../src/client.ts";
import { EncodeError, IncompleteError, MalformedError } from "../../src/errors.ts";
import { Got, Sent } from "../../src/frames.ts";
import { version } from "../../src/host.ts";
import { Numbers } from "../../src/request.ts";
import type { Type } from "../../src/types.ts";
import { type Generated, generated } from "../corpus/generated.ts";
import { described } from "../described.ts";
import { type Asked, against, end, frame } from "../fake.ts";
import { hex, shown } from "../hex.ts";
import { removed, scratch } from "../scratch.ts";
import { I64, TEXT } from "../values.ts";

const TEXTS: Type = { kind: "set", element: TEXT };
const NONE = new Uint8Array();
/** An End of the commit position 7/9@5 that says not every row was sent. */
const INCOMPLETE = "01 01 07 00 00 00 00 00 00 00 09 00 00 00 00 00 00 00 05 00 00 00 00 00 00 00 00 01 01 00";

let code: Generated;

/** Run `run` with a client bound to a bundle of three calls whose every Call is answered by `replies`. */
async function bound(replies: readonly Uint8Array[], run: (c: Client) => Promise<void>): Promise<Asked[]> {
  const directory = scratch();
  try {
    const params = ["n", "at"].map((name, i) => ({ name, type: i === 0 ? TEXT : I64 }));
    const calls = [{ name: "names", result: TEXTS }, { name: "count", params, result: I64 }] as const;
    code = await generated(described(calls), join(directory, "web.ts"));
    const answer = (a: Asked): Uint8Array => {
      if (a.kind === Sent.Ping) return frame(Got.Pong, 0, a.body);
      return a.kind === Sent.Call ? concat(replies) : NONE;
    };
    const options = { binding: code.binding, clientId: new Uint8Array(16).fill(7) };
    return await against(answer, async (client) => run(await client()), undefined, options);
  } finally {
    removed(directory);
  }
}

const call = (ordinal: number) => code.calls.get(ordinal)?.callable ?? assert.fail(`no call ${ordinal}`);

test("a call sends its ordinal and its arguments in declared order and returns its result's value", async () => {
  const one = [frame(Got.Rows, 1, hex("01 05 00 00 00 00 00 00 00")), frame(Got.End, 1, end(1))];
  const asked = await bound(one, async (c) => {
    const { value, end } = await call(2)(c, { at: -1n, n: "a" }, { priority: 3 });
    assert.deepEqual([value, end.commit, end.attempts], [5n, { epoch: 7n, lsn: 9n, history: 5n }, 1n]);
  });
  const sent = asked.find((a) => a.kind === Sent.Call)?.body ?? NONE;
  const [args, options] = ["0a 01 61 ff ff ff ff ff ff ff ff", "01 09 01 03"];
  assert.equal(shown(sent), shown(hex(`02 00 00 00 00 01 00 00 00 00 ${args} ${options}`)));
  await bound([frame(Got.Rows, 1, hex("02 01 62 01 61")), frame(Got.End, 1, end(2))], async (c) => {
    assert.deepEqual((await call(1)(c, null)).value, ["b", "a"]);
  });
});

test("a call under a request number is the same request each time it is sent", async () => {
  const asked = await bound([frame(Got.Rows, 1, hex("01 01 61")), frame(Got.End, 1, end(1))], async (c) => {
    const request = c.request(new Numbers(41n), call(1), null);
    assert.equal(request.number, 42n);
    assert.deepEqual((await c.send(request)).value, ["a"]);
  });
  const sent = asked.find((a) => a.kind === Sent.Call)?.body ?? NONE;
  assert.equal(shown(sent), shown(hex("01 00 00 00 00 01 00 00 00 00 00 01 02 08 2a 00 00 00 00 00 00 00")));
});

test("a result cut off is no value, and one element too many or too few is malformed", async () => {
  const row = frame(Got.Rows, 1, hex("01 01 61"));
  const number = frame(Got.Rows, 1, hex("01 05 00 00 00 00 00 00 00"));
  const cut = (rows: number): Uint8Array => frame(Got.End, 1, hex(`0${rows}`, "00".repeat(7), INCOMPLETE));
  const args = { n: "a", at: 1n };
  for (const [ordinal, held, replies, rows] of [
    [1, null, [row, cut(1)], ["a"]],
    [2, args, [cut(0)], []],
    [2, args, [number, cut(1)], [5n]],
  ] as const) {
    await bound(replies, async (c) => {
      const e: unknown = await call(ordinal)(c, held).catch((e: unknown) => e);
      assert.ok(e instanceof IncompleteError && !e.unsettled, String(e));
      assert.deepEqual([e.rows, e.end.commit], [rows, { epoch: 7n, lsn: 9n, history: 5n }]);
      await c.ping();
    });
  }
  for (const replies of [[frame(Got.End, 1, end(0))], [number, number, frame(Got.End, 1, end(2))]]) {
    await bound(replies, async (c) => {
      await assert.rejects(call(2)(c, args), MalformedError);
      await assert.rejects(c.ping(), { name: "UnwrittenError" });
    });
  }
});

test("a call is refused unsent on a connection of another bundle and with arguments of another type", async () => {
  const asked = await bound([], async (c) => {
    const held = { n: "a", at: 1n };
    for (const [args, why] of [
      [{ n: "a" }, "the arguments: the field at is missing"],
      [{ ...held, to: 1n }, "the arguments: a record holds a field its type lacks"],
      [{ ...held, at: 1 }, "the arguments: the field at: an I64 is no bigint of 64 bits"],
    ] as const) {
      await assert.rejects(call(2)(c, args), { name: "EncodeError", message: why });
    }
  });
  assert.ok(!asked.some((a) => a.kind === Sent.Call));
  const { binding } = code;
  const why = "the connection does not bind web-1.0 as the call's code does";
  for (const other of [
    undefined,
    { ...binding, bundle: "web-1.1" },
    { ...binding, pins: { ...binding.pins, position: 8n } },
    { ...binding, pins: version(7n, "0b".repeat(32)) },
    { ...binding, catalog: binding.pins },
  ]) {
    const options = other === undefined ? {} : { binding: other };
    const sent = await against(
      () => NONE,
      async (client) => {
        const c = await client();
        await assert.rejects(call(1)(c, null), { name: "EncodeError", message: why });
        assert.throws(() => c.request(new Numbers(0n), call(1), null), EncodeError);
      },
      undefined,
      options,
    );
    assert.deepEqual(sent.map((a) => a.kind), [Sent.Hello]);
  }
});
