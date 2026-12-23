import assert from "node:assert/strict";
import { mock, test } from "node:test";

import { concat, written } from "../../src/bytes.ts";
import type { Client } from "../../src/client.ts";
import {
  ConnectError,
  ConnectionError,
  EncodeError,
  MalformedError,
  RefusedError,
  ServerError,
  UnsettledError,
  UnwrittenError,
} from "../../src/errors.ts";
import { Got, Sent } from "../../src/frames.ts";
import { Numbers } from "../../src/request.ts";
import type { Type } from "../../src/types.ts";
import { type Asked, END, TXN, against, challenge, frame, ready } from "../fake.ts";
import { hex, shown } from "../hex.ts";

const NONE = new Uint8Array();
const TEXTS: Type = { kind: "set", element: { kind: "Text" } };
const CLIENT_ID = { clientId: new Uint8Array(16).fill(7) };

function refusal(value: string): Uint8Array {
  return written((w) => w.bytes(hex(value)));
}

const SERIALIZATION = refusal("31 3b 2a 00 00 00 00 00 00 00 00");
const SHUTDOWN = refusal("31 e1 03");
const CANCELLED = refusal("32 4e");

/** A value of each constructor of the prelude's `Notice`. */
const NOTICES: readonly string[] = [
  "6d 03 77 65 62 01 00 00 00 00 00 00 00",
  "6e 01 00 00 00 00 00 00 00",
  "6f 02 73 63 04 47 6f 6c 64",
  "70 03 77 65 62",
  "71 03 77 65 62 07 00 00 00 00 00 00 00",
  "72 03 77 65 62",
];

test("the Hello is the one the specification lays out, and Ready is read", async () => {
  const asked = await against(
    () => NONE,
    async (client) => {
      const c = await client();
      assert.deepEqual(
        [c.ready.maxFrame, c.ready.maxStreams, c.ready.server, c.ready.edition, c.ready.txnLimit],
        [16384, 8, "fake", "2026-10", undefined],
      );
    },
    undefined,
    { clientName: "t", database: "d" },
  );
  const hello = [
    "01 00 00 00 01 00 00 00",
    "00 00",
    "00 00 01 00",
    "00".repeat(16),
    "01 74 01 64 00",
    "04 70 65 65 72",
    "03 77 65 62",
    "00",
    "01 01 08 07 32 30 32 36 2d 31 30",
  ];
  assert.deepEqual([asked[0]?.kind, shown(asked[0]?.body ?? NONE)], [Sent.Hello, shown(hex(...hello))]);
});

test("a handshake answered with anything but the specification's Ready or refusal fails", async () => {
  const error = (code: string): Uint8Array => frame(Got.Error, 0, hex(code, "00"));
  const cases = [
    ["AuthFailed", error("02 00"), RefusedError],
    ["a code no reason has", error("17 00"), MalformedError],
    ["the code 0", error("00 00"), MalformedError],
    ["another protocol", frame(Got.Ready, 0, ready("2026-10", 1)), MalformedError],
    ["another edition", frame(Got.Ready, 0, ready("2027-04")), ConnectError],
    ["a challenge to peer", frame(Got.AuthChallenge, 0, hex("00")), MalformedError],
    ["a frame past 16384 bytes", frame(Got.Ready, 0, new Uint8Array(16385)), MalformedError],
    ["a request's message", frame(Got.End, 1, END), MalformedError],
  ] as const;
  for (const [what, hello, expected] of cases) {
    await against(() => NONE, async (client) => assert.rejects(client(), expected, what), hello);
  }
});

test("a reply that breaks the protocol closes the connection as malformed", async () => {
  const row = frame(Got.Rows, 1, hex("01 01 61"));
  const cases: readonly (readonly [string, Uint8Array])[] = [
    ["an unknown kind", frame(0x5a, 1, NONE)],
    ["a push of no length", frame(Got.Push, 0, NONE)],
    ["a push of no constructor", frame(Got.Push, 0, refusal(""))],
    ["a push of another sum's constructor", frame(Got.Push, 0, refusal("4e"))],
    ["a push of a constructor the edition lacks", frame(Got.Push, 0, refusal("73"))],
    ["a push cut short", frame(Got.Push, 0, refusal("70 03 77 65"))],
    ["a push with a byte past its value", frame(Got.Push, 0, refusal("70 03 77 65 62 00"))],
    ["a push with a byte past its body", frame(Got.Push, 0, concat([refusal(NOTICES[3] ?? ""), hex("00")]))],
    ["a push on a request's stream", frame(Got.Push, 1, refusal(NOTICES[3] ?? ""))],
    ["an Arrow schema", frame(0x52, 1, NONE)],
    ["a stream never opened", frame(Got.End, 2, END)],
    ["a stream already closed", concat([frame(Got.End, 1, END), frame(Got.End, 1, END)])],
    ["a ResultType to a Call", frame(Got.ResultType, 1, hex("08 00"))],
    ["a TxnOpened to a Call", frame(Got.TxnOpened, 1, TXN)],
    ["a row not of the result's type", frame(Got.Rows, 1, hex("01 01 ff"))],
    ["bytes after the rows", frame(Got.Rows, 1, hex("01 01 61 00"))],
    ["an End cut short", concat([row, frame(Got.End, 1, END.subarray(1))])],
    ["an End with an unknown option", frame(Got.End, 1, concat([END.subarray(0, 11), hex("01 02 00")]))],
    ["an Error of a class the edition lacks", frame(Got.Error, 1, refusal("34 4e"))],
    ["an Error of a reason the edition lacks", frame(Got.Error, 1, refusal("32 3b"))],
    ["a second Ready", frame(Got.Ready, 0, ready())],
    ["a Pong to no Ping", frame(Got.Pong, 0, TXN)],
  ];
  for (const [what, reply] of cases) {
    await against(
      (a) => (a.kind === Sent.Call ? reply : NONE),
      async (client) => {
        const c = await client();
        const [first] = await Promise.allSettled([c.call(1, NONE, TEXTS)]);
        const early = what === "a stream already closed";
        assert.equal(first?.status, early ? "fulfilled" : "rejected", what);
        if (first?.status === "rejected") {
          assert.ok(first.reason instanceof MalformedError, `${what}: ${String(first.reason)}`);
        }
        const later: unknown = await c.ping().catch((e: unknown) => e);
        assert.ok(later instanceof UnwrittenError, `${what}: ${String(later)}`);
        assert.ok(later.cause instanceof MalformedError, `${what}: ${String(later.cause)}`);
      },
    );
  }
});

test("a push of each notice is dropped between frames of a call and inside a transaction", async () => {
  const pushes = concat(NOTICES.map((n) => frame(Got.Push, 0, refusal(n))));
  const asked = await against(
    (a) => {
      const replies = new Map<number, Uint8Array>([
        [Sent.Begin, frame(Got.TxnOpened, a.stream, TXN)],
        [
          Sent.Call,
          concat([
            frame(Got.Rows, a.stream, hex("01 02 61"), true),
            pushes,
            frame(Got.Rows, a.stream, hex("62")),
            frame(Got.End, a.stream, END),
          ]),
        ],
        [Sent.Commit, frame(Got.End, a.stream, END)],
        [Sent.Ping, frame(Got.Pong, 0, a.body)],
      ]);
      const reply = replies.get(a.kind);
      return reply === undefined ? NONE : concat([pushes, reply]);
    },
    async (client) => {
      const c = await client();
      const { value } = await c.transact({ attempts: 1 }, (txn) => c.call(1, NONE, TEXTS, { txn }));
      assert.deepEqual(value.rows, ["ab"]);
      await c.ping();
    },
    concat([frame(Got.Ready, 0, ready()), pushes]),
  );
  assert.deepEqual(
    asked.map((a) => a.kind).filter((k) => k !== Sent.Credit),
    [Sent.Hello, Sent.Begin, Sent.Call, Sent.Commit, Sent.Ping],
  );
});

test("data messages split at every byte join, whatever streams they alternate with", async () => {
  const long = "x".repeat(20);
  const split = (kind: number, body: Uint8Array): Uint8Array =>
    concat([
      ...[...body].flatMap((byte) => [1, 2].map((s) => frame(kind, s, Uint8Array.of(byte), true))),
      ...[1, 2].map((s) => frame(kind, s, NONE)),
    ]);
  const rows = concat([hex("01 14"), new TextEncoder().encode(long)]);
  const asked = await against(
    (a) => {
      if (a.kind !== Sent.CallText || a.stream !== 2) return NONE;
      const ends = [1, 2].map((s) => frame(Got.End, s, END));
      return concat([split(Got.ResultType, hex("08 00")), split(Got.Rows, rows), ...ends]);
    },
    async (client) => {
      const c = await client();
      for (const { results } of await Promise.all([c.text("t"), c.text("t")])) {
        assert.deepEqual(results, [{ type: { kind: "Text" }, ordered: false, rows: [long] }]);
      }
    },
  );
  const texts = asked.filter((a) => a.kind === Sent.CallText);
  assert.equal(texts.length, 2);
});

test("a reply that ends inside a message returns whole messages alone", async () => {
  const cut = hex("00 00 00 00 00 00 00 00 01 00 00 01 01 00");
  const ends = [
    [frame(Got.End, 1, cut), "incomplete"],
    [frame(Got.Error, 1, CANCELLED), "Cancelled"],
    [frame(Got.End, 1, END), "malformed"],
  ] as const;
  for (const [end, outcome] of ends) {
    const reply = concat([
      frame(Got.Rows, 1, hex("01 02 61 62")),
      frame(Got.Rows, 1, hex("01 04 61"), true),
      end,
    ]);
    await against(
      (a) => {
        if (a.kind === Sent.Ping) return frame(Got.Pong, 0, a.body);
        return a.kind === Sent.Call ? reply : NONE;
      },
      async (client) => {
        const c = await client();
        const replied = c.call(1, NONE, TEXTS);
        if (outcome === "malformed") {
          await assert.rejects(replied, MalformedError);
          await assert.rejects(c.ping(), UnwrittenError);
          return;
        }
        if (outcome === "Cancelled") {
          await assert.rejects(replied, { reason: outcome });
        } else {
          const { rows, end } = await replied;
          assert.deepEqual([rows, end.incomplete], [["ab"], true]);
        }
        await c.ping();
      },
    );
  }
});

test("ad hoc text reads each result by its own type, and rows before a type are malformed", async () => {
  const replies = [
    concat([
      frame(Got.ResultType, 1, hex("08 01")),
      frame(Got.Rows, 1, hex("01 01 62")),
      frame(Got.Rows, 1, hex("01 01 61")),
      frame(Got.ResultType, 1, hex("04 00")),
      frame(Got.End, 1, END),
    ]),
    frame(Got.Rows, 2, hex("01 01 62")),
  ];
  const asked = await against(
    (a) => (a.kind === Sent.CallText ? (replies[a.stream - 1] ?? NONE) : NONE),
    async (client) => {
      const c = await client();
      const { results } = await c.text("t", [{ name: "p", type: { kind: "I8" }, value: 5 }]);
      assert.deepEqual(results, [
        { type: { kind: "Text" }, ordered: true, rows: ["b", "a"] },
        { type: { kind: "I64" }, ordered: false, rows: [] },
      ]);
      await assert.rejects(c.text("t"), MalformedError);
    },
    undefined,
    { credit: 16384 },
  );
  const [text] = asked.filter((a) => a.kind === Sent.CallText);
  assert.equal(shown(text?.body ?? NONE), shown(hex("01 74 00 00 40 00 00 00 00 00 00 01 01 70 01 05 00")));
});

test("each data frame's bytes are granted back while its stream is open", async () => {
  const asked = await against(
    (a) => {
      if (a.kind === Sent.Call) return frame(Got.Rows, 1, hex("01 02 61 61"));
      return a.kind === Sent.Credit ? frame(Got.End, 1, END) : NONE;
    },
    async (client) => {
      const { rows } = await (await client()).call(1, NONE, TEXTS);
      assert.deepEqual(rows, ["aa"]);
    },
  );
  const credits = asked.filter((a) => a.kind === Sent.Credit);
  assert.deepEqual(credits.map((a) => [a.stream, shown(a.body)]), [[1, "04000000"]]);
});

test("Cancel follows its request at once or later, and is never sent after the reply", async () => {
  const asked = await against(
    (a) => (a.kind === Sent.Cancel ? frame(Got.Error, a.stream, CANCELLED) : NONE),
    async (client) => {
      const c = await client();
      const cancelled = { reason: "Cancelled", class: "Rejected" };
      const together = c.startCall(1, NONE, TEXTS, {}, true);
      await assert.rejects(together.reply, cancelled);
      together.cancel();
      const later = c.startText("t");
      later.cancel();
      await assert.rejects(later.reply, cancelled);
      later.cancel();
    },
  );
  assert.deepEqual(
    asked.slice(1).map((a) => [a.kind, a.stream]),
    [
      [Sent.Call, 1],
      [Sent.Cancel, 1],
      [Sent.CallText, 2],
      [Sent.Cancel, 2],
    ],
  );
});

test("a failure says whether the request it ended may have committed", async () => {
  const failed = async (
    reply: Uint8Array | null,
    timeoutMs = 30_000,
  ): Promise<{ first: unknown; second: unknown }> => {
    let first: unknown;
    let second: unknown;
    await against(
      (a) => (a.kind === Sent.Commit ? reply : NONE),
      async (client) => {
        const c = await client();
        first = await c.commit(42n).catch((e: unknown) => e);
        second = await c.commit(42n).catch((e: unknown) => e);
      },
      undefined,
      { timeoutMs },
    );
    return { first, second };
  };
  const closed = await failed(null);
  assert.ok(closed.first instanceof ConnectionError && closed.first.unsettled);
  assert.ok(closed.second instanceof UnwrittenError && !closed.second.unsettled);
  const silent = await failed(NONE, 50);
  assert.ok(silent.first instanceof ConnectionError && silent.first.reason === "timeout");
  const ended = await failed(frame(Got.Error, 0, refusal("33 68 00")));
  assert.ok(ended.first instanceof ConnectionError && ended.first.unsettled);
  assert.ok(ended.first.cause instanceof ServerError && ended.first.cause.reason === "Malformed");
  const stopped = await failed(frame(Got.Error, 1, SHUTDOWN));
  assert.ok(stopped.first instanceof ServerError && stopped.first.unsettled);
  const refused = await failed(frame(Got.Error, 1, CANCELLED));
  assert.ok(refused.first instanceof ServerError && !refused.first.unsettled);
});

/** Run `run` with a connected client whose waits are 100 ms of a clock only `mock` moves. */
async function clocked(
  answer: (a: Asked) => Uint8Array,
  run: (c: Client, ended: () => boolean) => Promise<void>,
): Promise<void> {
  await against(
    answer,
    async (client) => {
      const c = await client();
      mock.timers.enable({ apis: ["setTimeout"] });
      try {
        mock.timers.tick(1000);
        let ended = false;
        const waiting = c.call(1, NONE, TEXTS).catch((e: unknown) => {
          ended = true;
          return e;
        });
        await run(c, () => ended);
        const e = await waiting;
        assert.ok(e instanceof ConnectionError && e.reason === "timeout", String(e));
      } finally {
        mock.timers.reset();
      }
    },
    undefined,
    { timeoutMs: 100 },
  );
}

test("the wait for a server that answers nothing runs from the oldest request, whatever is sent", async () => {
  await clocked(
    () => NONE,
    async (c, ended) => {
      for (const send of [() => c.ping(), () => c.text("t"), () => c.goodbye()]) {
        mock.timers.tick(33);
        send().catch(() => {});
      }
      await new Promise<void>((later) => setImmediate(later));
      assert.ok(!ended(), "99 ms after the request");
      mock.timers.tick(1);
    },
  );
});

test("each byte received starts the wait anew", async () => {
  await clocked(
    (a) => {
      if (a.kind === Sent.Ping) return frame(Got.Pong, 0, a.body);
      return a.kind === Sent.Call ? frame(Got.Rows, 1, hex("01 01 61")) : NONE;
    },
    async (c, ended) => {
      for (let i = 0; i < 3; i++) {
        mock.timers.tick(60);
        await c.ping();
      }
      mock.timers.tick(99);
      await new Promise<void>((later) => setImmediate(later));
      assert.ok(!ended(), "99 ms after the last Pong");
      mock.timers.tick(1);
    },
  );
});

/** Run a transaction of one call, each Call and Commit answered by the next of its replies. */
async function transacted(
  calls: readonly (Uint8Array | null)[],
  commits: readonly (Uint8Array | null)[],
  run: (transact: (client: Client) => Promise<unknown>, client: () => Promise<Client>) => Promise<void>,
  numbers?: Numbers,
): Promise<string> {
  const left = { [Sent.Call]: [...calls], [Sent.Commit]: [...commits] };
  const asked = await against(
    (a) => {
      if (a.kind === Sent.Begin) return frame(Got.TxnOpened, a.stream, TXN);
      if (a.kind === Sent.Rollback) return frame(Got.End, a.stream, END);
      if (a.kind !== Sent.Call && a.kind !== Sent.Commit) return NONE;
      const body = left[a.kind].shift();
      assert.ok(body !== undefined, "a request past the replies");
      return body && frame(body === END ? Got.End : Got.Error, a.stream, body);
    },
    (client) =>
      run(
        (c) =>
          c.transact({ attempts: 3, ...(numbers && { numbers }) }, async (txn) => {
            await c.call(1, NONE, TEXTS, { txn });
            return txn;
          }),
        client,
      ),
    undefined,
    CLIENT_ID,
  );
  const letters = new Map<number, string>([
    [Sent.Begin, "b"],
    [Sent.Call, "c"],
    [Sent.Commit, "C"],
    [Sent.Rollback, "r"],
  ]);
  return asked.map((a) => letters.get(a.kind) ?? "").join("");
}

test("a transaction runs again on Serialization alone, up to its attempts", async () => {
  const sent = await transacted([END, SERIALIZATION, END], [SERIALIZATION, END], async (transact, client) => {
    assert.deepEqual(
      await transact(await client()).then((c) => {
        const { value, attempts } = c as { value: bigint; attempts: number };
        return [value, attempts];
      }),
      [42n, 3],
    );
  });
  assert.equal(sent, "bcCbcbcC");
  const spent = await transacted([END, END, END], Array(3).fill(SERIALIZATION), async (transact, client) => {
    await assert.rejects(transact(await client()), { reason: "Serialization" });
  });
  assert.equal(spent, "bcCbcCbcC");
  const refused = await transacted([CANCELLED], [], async (transact, client) => {
    await assert.rejects(transact(await client()), { reason: "Cancelled" });
  });
  assert.equal(refused, "bcr");
});

test("a function's own error rolls its transaction back and is thrown as it is", async () => {
  const thrown = new Error("the caller's");
  const asked = await against(
    (a) => {
      if (a.kind === Sent.Begin) return frame(Got.TxnOpened, a.stream, TXN);
      return frame(Got.End, a.stream, END);
    },
    async (client) => {
      const c = await client();
      const run = c.transact({ attempts: 2 }, () => Promise.reject(thrown));
      assert.equal(await run.catch((e: unknown) => e), thrown);
    },
  );
  assert.deepEqual(asked.map((a) => a.kind), [Sent.Hello, Sent.Begin, Sent.Rollback]);
});

test("a Commit whose outcome is unknown is sent again unchanged under its client id", async () => {
  const commits: Uint8Array[] = [];
  let replies = 0;
  await against(
    (a) => {
      if (a.kind === Sent.Begin) return frame(Got.TxnOpened, a.stream, TXN);
      if (a.kind !== Sent.Commit) return NONE;
      commits.push(a.body);
      replies += 1;
      return replies === 1 ? null : frame(Got.End, a.stream, END);
    },
    async (client) => {
      const options = { attempts: 3, numbers: new Numbers(811n) };
      const lost: unknown = await (await client())
        .transact(options, () => Promise.resolve(1))
        .catch((e: unknown) => e);
      assert.ok(lost instanceof UnsettledError && lost.unsettled, String(lost));
      assert.equal(lost.request.number, 812n);
      await (await client()).send(lost.request);
    },
    undefined,
    CLIENT_ID,
  );
  const body = "2a 00 00 00 00 00 00 00 01 01 08 2c 03 00 00 00 00 00 00";
  assert.deepEqual(commits.map(shown), [shown(hex(body)), shown(hex(body))]);
});

test("a request number needs a client id, and a transaction's call takes none", async () => {
  await against(
    () => NONE,
    async (client) => {
      const c = await client();
      assert.throws(() => c.textRequest(new Numbers(0n), "t"), EncodeError);
      const txn = { txn: 42n };
      await assert.rejects(c.text("t", [], { ...txn, durability: "local" }), EncodeError);
      await assert.rejects(c.call(1, NONE, TEXTS, { ...txn, retry: 1 }), EncodeError);
      assert.throws(() => new Numbers((1n << 64n) - 1n).draw(), EncodeError);
    },
  );
  await against(
    () => NONE,
    async (client) => {
      const request = (await client()).textRequest(new Numbers(0n), "t");
      await against(
        () => NONE,
        async (other) => assert.rejects((await other()).send(request), EncodeError),
      );
    },
    undefined,
    CLIENT_ID,
  );
});

test("Ping waits for its own Pong and Goodbye for the server to close", async () => {
  const asked = await against(
    (a) => {
      if (a.kind === Sent.Ping) return frame(Got.Pong, 0, a.body);
      return a.kind === Sent.Goodbye ? null : NONE;
    },
    async (client) => {
      const c = await client();
      await Promise.all([c.ping(), c.ping()]);
      await c.goodbye();
      await assert.rejects(c.ping(), UnwrittenError);
    },
  );
  assert.deepEqual(asked.map((a) => a.kind), [Sent.Hello, Sent.Ping, Sent.Ping, Sent.Goodbye]);
});

test("SCRAM without a password, or an unknown mechanism, is refused before any connection", async () => {
  let refused = 0;
  const auths: readonly unknown[] = [
    ...["SCRAM-SHA-256", "SCRAM-SHA-256-PLUS"].flatMap((mechanism) => [
      { mechanism },
      { mechanism, password: undefined },
      { mechanism, password: NONE },
    ]),
    ...["scram-sha-256", "SCRAM-SHA-512", "", undefined].flatMap((mechanism) => [
      { mechanism },
      { mechanism, password: "p" },
    ]),
    "peer",
    null,
  ];
  for (const auth of auths) {
    const asked = await against(
      () => NONE,
      (client) => assert.rejects(client(), { name: "ConnectError", reason: "options" }),
      undefined,
      { auth: auth as never },
    );
    assert.deepEqual(asked, []);
    refused += 1;
  }
  assert.equal(refused, 16);
});

test("a server that sends Ready without proving the password's verifier is refused", async () => {
  for (const final of ["", "v=AAAA", "e=invalid-proof"]) {
    await against(
      () => NONE,
      async (client) => assert.rejects(client(), { name: "ConnectError", reason: "scram" }, final),
      frame(Got.Ready, 0, ready("2026-10", 0, new TextEncoder().encode(final))),
      { auth: { mechanism: "SCRAM-SHA-256", password: "p" } },
    );
  }
});

test("a server that goes on with the handshake before the client answers is malformed", async () => {
  await against(
    () => NONE,
    async (client) => assert.rejects(client(), MalformedError),
    (hello) => concat(Array(3).fill(challenge(hello))),
    { auth: { mechanism: "SCRAM-SHA-256", password: "p" } },
  );
});

test("a frame as large as the Hello accepts is taken in the write that holds Ready", async () => {
  const push = (size: number): Uint8Array => {
    const text = written((w) => w.text("x".repeat(size)));
    return frame(Got.Push, 0, written((w) => w.bytes(concat([hex("70"), text]))));
  };
  await against(
    (a) => frame(Got.Pong, 0, a.body),
    async (client) => (await client()).ping(),
    concat([frame(Got.Ready, 0, ready()), push(20_000), push(60_000)]),
  );
  await against(
    (a) => frame(Got.Pong, 0, a.body),
    async (client) => {
      const later: unknown = await (await client()).ping().catch((e: unknown) => e);
      assert.ok(later instanceof UnwrittenError && later.cause instanceof MalformedError);
    },
    concat([frame(Got.Ready, 0, ready()), push(70_000)]),
  );
});

test("a TCP address without TLS, or without authorities, is refused before any connection", async () => {
  const { Client: C } = await import("../../src/client.ts");
  const auth = { mechanism: "SCRAM-SHA-256", password: "p" } as const;
  const address = { host: "127.0.0.1", port: 1 };
  const plain = { address, role: "web", auth } as unknown as Parameters<typeof C.connect>[0];
  await assert.rejects(C.connect(plain), { reason: "plaintext" });
  const trusting = { ...address, tls: { ca: "" } };
  await assert.rejects(C.connect({ address: trusting, role: "web", auth }), { reason: "options" });
  const bound = { ...auth, mechanism: "SCRAM-SHA-256-PLUS" } as const;
  await assert.rejects(C.connect({ address: { unix: "/none" }, role: "web", auth: bound }), {
    reason: "unbindable",
  });
  await assert.rejects(C.connect({ address: { unix: "/none" }, role: "web", auth, edition: "1" }), {
    reason: "edition",
  });
});
