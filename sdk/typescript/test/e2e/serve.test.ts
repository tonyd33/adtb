import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import { userInfo } from "node:os";
import { join } from "node:path";
import { after, before, test } from "node:test";

import {
  type Address,
  type Auth,
  type Binding,
  Client,
  type ClientOptions,
  CivilDate,
  DateTime,
  Decimal,
  Duration,
  type Fields,
  Instant,
  Numbers,
  Period,
  RefusedError,
  Time,
  type Type,
  type Value,
  ZonedDateTime,
  typeOfJson,
} from "../../src/index.ts";
import { hex } from "../hex.ts";
import { Home, adtb, given } from "../served.ts";

const SCHEMA = `module test
add module test
add type Item { id: Key items, name: Text }
  = Priced { price: Decimal 2 }
  | Free
add relation items : Item key id generate sequence unique (name)
`;

const BUNDLE = `
query named (n: Text) -> Set { name: Text } = from i in items where i.name == n select { name: i.name }
txn add_free (n: Text) -> () = transact
  insert items.Free { name: n }
`;

const TEXT: Type = { kind: "Text" };
const home = new Home();
const password = Buffer.from(randomBytes(18)).toString("base64");
const tls = (name: string): string => readFileSync(join(given("ADTB_TLS"), name), "utf8");

let unix: Address;
let tcp: Extract<Address, { host: string }>;
let binding: Binding;
const calls = new Map<string, { ordinal: number; result: Type }>();

function auth(mechanism: "SCRAM-SHA-256" | "SCRAM-SHA-256-PLUS", secret = password): Auth {
  return { mechanism, password: secret };
}

async function using<T>(
  options: Partial<ClientOptions>,
  run: (client: Client) => Promise<T>,
): Promise<T> {
  const client = await Client.connect({ address: unix, role: "owner", auth: { mechanism: "peer" }, ...options });
  try {
    const out = await run(client);
    await client.goodbye();
    return out;
  } finally {
    client.close();
  }
}

/** Returns the principal the server records for a connection made with `options`. */
async function principal(options: Partial<ClientOptions>): Promise<Value | undefined> {
  return using(options, async (c) => {
    const { results } = await using({}, (owner) => owner.text("from s in sys::sessions select s"));
    const rows = (results[0]?.rows ?? []) as readonly Fields[];
    return rows.find((r) => r["id"] === c.ready.connection)?.["principal"];
  });
}

before(async () => {
  const schema = home.file("0001.adt", SCHEMA);
  const db = join(home.path, "store.db");
  adtb(["--create", "--schema", schema, db], 'insert items.Priced { name: "a", price: 1.50 }\n');
  const log = `from m in catalog::migrations select m.hash`;
  const hash = adtb([db, "-c", log]).trim().replace(/^0x/, "");
  const header = `bundle web-1.0 pins 1 (${hash}) edition "2026-10"\nimport test\n`;
  const bundle = home.file("web.adb", header + BUNDLE);
  const described = JSON.parse(adtb(["describe", "--log", home.path, bundle]));
  binding = {
    bundle: described.bundle.name,
    pins: { position: BigInt(described.bundle.pins.position), hash: hex(described.bundle.pins.hash) },
    edition: described.edition,
  };
  for (const call of described.bundle.calls) {
    calls.set(call.name, { ordinal: call.ordinal, result: typeOfJson(call.result) });
  }
  adtb([db, "-c", "create role web"]);
  adtb([db, "-c", `map peer "${userInfo().username}" on local to owner`]);
  const certificates = given("ADTB_TLS");
  const { addresses } = await home.serve(
    [
      db,
      ...["--bundle", bundle],
      ...["--unix", join(home.path, "s"), "--tcp", "127.0.0.1:0"],
      ...["--tls-cert", join(certificates, "server.pem"), "--tls-key", join(certificates, "server.key")],
      ...["--tls-client-ca", join(certificates, "ca.pem")],
    ],
    2,
  );
  const [socket, address] = addresses;
  assert.ok(socket !== undefined && address !== undefined);
  unix = { unix: socket };
  const [host, port] = address.split(":");
  tcp = { host: String(host), port: Number(port), tls: { ca: tls("ca.pem") } };
  await using({}, async (c) => {
    for (const name of ["owner", "web"]) {
      await c.text(`alter role ${name} password p`, [{ name: "p", type: TEXT, value: password }]);
    }
  });
});

after(() => home.removed());


/** Returns the ordinal and result type of the call `name`, and its one argument `n` encoded. */
function call(client: Client, name: string, n: string): [number, Uint8Array, Type] {
  const { ordinal, result } = calls.get(name) ?? assert.fail(`no call ${name}`);
  return [ordinal, client.encode(TEXT, n), result];
}

test("each mechanism connects as its role over the transport that takes it", async () => {
  const ways: readonly Partial<ClientOptions>[] = [
    { auth: { mechanism: "peer" } },
    { auth: auth("SCRAM-SHA-256") },
    { address: tcp, auth: auth("SCRAM-SHA-256-PLUS") },
    { address: tcp, auth: auth("SCRAM-SHA-256-PLUS"), role: "web" },
  ];
  for (const way of ways) {
    assert.equal(await principal(way), way.role ?? "owner");
  }
});

test("every failure to authenticate is refused alike, with code 2 and nothing more", async () => {
  const identity = { cert: tls("client.pem"), key: tls("client.key") };
  const presented = { ...tcp, tls: { ...tcp.tls, identity } };
  const certificate = { address: presented, auth: { mechanism: "certificate" } } as const;
  const wrong = Buffer.from(randomBytes(18)).toString("base64");
  const refused: readonly (readonly [string, Partial<ClientOptions>])[] = [
    ["a wrong password", { auth: auth("SCRAM-SHA-256", wrong) }],
    ["a wrong password over TLS", { address: tcp, auth: auth("SCRAM-SHA-256-PLUS", wrong) }],
    ["an unknown role", { role: "nobody", auth: auth("SCRAM-SHA-256") }],
    ["an unknown role over TLS", { address: tcp, role: "nobody", auth: auth("SCRAM-SHA-256-PLUS") }],
    ["an unmapped certificate", { ...certificate, role: "web" }],
    ["no certificate", { ...certificate, address: tcp, role: "web" }],
    ["a peer mapped to another role", { role: "web" }],
    ["SCRAM without binding over TLS", { address: tcp, auth: auth("SCRAM-SHA-256") }],
  ];
  const alike = async (what: string, options: Partial<ClientOptions>): Promise<void> => {
    const e: unknown = await using(options, async () => "connected").catch((e: unknown) => e);
    assert.ok(e instanceof RefusedError, `${what}: ${String(e)}`);
    assert.deepEqual([e.code, e.reason, e.message], [2, "AuthFailed", "AuthFailed"], what);
  };
  for (const [what, options] of refused) await alike(what, options);
  await using({}, (c) => c.text('map peer "CN=client" on tcp to web'));
  assert.equal(await principal({ ...certificate, role: "web" }), "web");
  await alike("a certificate mapped to another role", { ...certificate, role: "owner" });
});

test("a server the client's authorities do not vouch for by name is not connected to", async () => {
  const untrusted = { ...tcp, tls: { ca: tls("client.pem") } };
  const misnamed = { ...tcp, tls: { ...tcp.tls, name: "localhost" } };
  for (const address of [untrusted, misnamed]) {
    const connect = using({ address, auth: auth("SCRAM-SHA-256-PLUS") }, async () => {});
    await assert.rejects(connect, { name: "ConnectError", reason: "transport" });
  }
});

test("a value of each type a parameter takes comes back from the server as it was sent", async () => {
  const values: readonly (readonly [Type, Value])[] = [
    [{ kind: "I8" }, -128],
    [{ kind: "I16" }, 32767],
    [{ kind: "I32" }, -5],
    [{ kind: "I64" }, 2n ** 63n - 1n],
    [{ kind: "F32" }, 1.5],
    [{ kind: "F64" }, 0.1],
    [{ kind: "Decimal", scale: 2 }, new Decimal(-12345n, 2)],
    [TEXT, "\u00e9 \u{1f600}"],
    [{ kind: "Bytes" }, hex("00 ff")],
    [{ kind: "Instant" }, new Instant(-1n)],
    [{ kind: "Date" }, new CivilDate(20_000)],
    [{ kind: "Time" }, new Time(1n)],
    [{ kind: "DateTime" }, new DateTime(1n)],
    [{ kind: "Duration" }, new Duration(-7n)],
    [{ kind: "Period" }, new Period(1, -2)],
    [{ kind: "ZonedDateTime" }, new ZonedDateTime(new DateTime(0n), "UTC", 0)],
  ];
  await using({}, async (c) => {
    for (const [type, value] of values) {
      const text = 'from i in items where i.name == "a" select { v: p, o: Some { value: p }, b: True }';
      const { results } = await c.text(text, [{ name: "p", type, value }]);
      const [row] = results[0]?.rows ?? [];
      assert.deepEqual({ ...(row as Fields) }, { v: value, o: value, b: true }, type.kind);
    }
  });
});

test("a bound connection's calls and transactions take effect as they are answered", async () => {
  const clientId = randomBytes(16);
  const names = async (c: Client, n: string): Promise<unknown[]> => {
    const { rows } = await c.call(...call(c, "named", n));
    return rows.map((r) => (r as Fields)["name"]);
  };
  await using({ binding, clientId, address: tcp, auth: auth("SCRAM-SHA-256-PLUS") }, async (c) => {
    assert.deepEqual(await names(c, "a"), ["a"]);
    const added = await c.call(...call(c, "add_free", "b"));
    assert.deepEqual([added.rows, added.end.attempts], [[null], 1n]);
    assert.ok(added.end.commit, "a transaction's End has its commit position");
    assert.deepEqual(await names(c, "b"), ["b"]);
    await assert.rejects(c.call(...call(c, "add_free", "b")), { class: "Rejected", reason: "Violated" });

    const rolled = await c.begin();
    await c.call(...call(c, "add_free", "c"), { txn: rolled });
    await c.rollback(rolled);
    assert.deepEqual(await names(c, "c"), []);
    await assert.rejects(c.commit(rolled), { reason: "UnknownTransaction" });

    const { value, attempts } = await c.transact({ attempts: 2 }, async (txn) => {
      await c.call(...call(c, "add_free", "c"), { txn });
      return (await c.call(...call(c, "named", "c"), { txn })).rows.length;
    });
    assert.deepEqual([value, attempts, await names(c, "c")], [1, 1, ["c"]]);
    await c.ping();
  });
});

test("a write sent again under its request number takes effect once", async () => {
  const clientId = randomBytes(16);
  const make = (c: Client): Promise<unknown> => {
    const request = c.callRequest(new Numbers(0n), ...call(c, "add_free", "once"));
    return c.send(request).then(async (first) => {
      await using({ binding, clientId }, async (again) => {
        assert.deepEqual((await again.send(request)).end.commit, first.end.commit);
      });
    });
  };
  await using({ binding, clientId }, make);
});

test("two transactions that conflict both commit, one of them run again", async () => {
  await using({}, async (c) => {
    let met = 0;
    let release = (): void => {};
    const both = new Promise<void>((resolve) => {
      release = resolve;
    });
    const run = (own: string): Promise<{ readonly attempts: number }> =>
      c.transact({ attempts: 5 }, async (txn) => {
        const { results } = await c.text("from i in items select i.name", [], { txn });
        met += 1;
        if (met === 2) release();
        await both;
        const name = `${own}${results[0]?.rows.length}`;
        const param = { name: "n", type: TEXT, value: name };
        await c.text("insert items.Free { name: n }", [param], { txn });
      });
    const ran = await Promise.all([run("x"), run("y")]);
    const attempts = ran.map((r) => r.attempts).sort();
    assert.deepEqual(attempts, [1, 2]);
  });
});

test("a row larger than the least credit arrives whole on a connection that serves on", async () => {
  await using({ credit: 16384 }, async (c) => {
    for (const length of [16_379, 16_380, 200_000]) {
      const long = "x".repeat(length);
      const text = 'from i in items where i.name == "a" select p';
      const { results } = await c.text(text, [{ name: "p", type: TEXT, value: long }]);
      assert.equal(results.length, 1);
      assert.ok(results[0]?.rows.length === 1 && results[0].rows[0] === long, `${length} bytes`);
    }
    await c.ping();
  });
});

test("results past the credit first granted arrive whole on streams that run at once", async () => {
  await using({ credit: 16384, maxFrame: 16384 }, async (c) => {
    const long = "x".repeat(10_000);
    const param = { name: "p", type: TEXT, value: long };
    const text = Array(10).fill('from i in items where i.name == "a" select p').join("\n");
    const all = await Promise.all(Array.from({ length: 8 }, () => c.text(text, [param])));
    for (const { results } of all) {
      assert.deepEqual(results.map((r) => r.rows), Array(10).fill([long]));
    }
  });
});
