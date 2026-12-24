import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { written } from "../../src/bytes.ts";
import { Edition, edition, readBundle } from "../../src/edition.ts";
import { DescriptorError, MalformedError } from "../../src/errors.ts";
import { Duration } from "../../src/value.ts";
import { hex, shown } from "../hex.ts";

const TEXT = readFileSync(new URL("../../../editions/2026-10.json", import.meta.url), "utf8");

test("a descriptor of another format, version, key or kind is refused", () => {
  assert.equal(new Edition(TEXT).name, "2026-10");
  const changed = (from: string, to: string): string => {
    assert.ok(TEXT.includes(from), from);
    return TEXT.replace(from, to);
  };
  const cases = [
    "{",
    "null",
    changed('"adtb-descriptor"', '"adtb-trace"'),
    changed('"version": 2', '"version": 1'),
    changed('"version": 2', '"version": "2"'),
    changed('"version": 2', '"version": 2, "added": 0'),
    changed('"edition": "2026-10",', ""),
    changed('"bundle": null', '"bundle": {}'),
    changed('"kind": "Duration"', '"kind": "Interval"'),
    changed('"kind": "Duration"', '"kind": "Duration", "scale": 1'),
    changed('"tag": "59"', '"tag": 59'),
    changed('"tag": "59"', '"tag": "60"'),
    changed('"name": "Fatal"', '"name": "Final"'),
    changed('"notice": {', '"notices": {'),
    changed('"name": "Shutdown"', '"name": "Closing"'),
  ];
  for (const text of cases) assert.throws(() => new Edition(text), DescriptorError, text.slice(0, 200));
});

test("a bundle's descriptor reads as what it states, and one that states less or more is refused", () => {
  const version = (position: string, digits: string): object => ({ position, hash: digits.repeat(32) });
  const call = {
    ...{ ordinal: 1, name: "named", kind: "query" },
    ...{ params: [{ name: "n", type: { kind: "Text" } }], result: { kind: "I64" } },
  };
  const bundle = { name: "web-1.0", pins: version("9007199254740993", "0a"), catalog: null, calls: [call] };
  const text = (changes: object): string =>
    JSON.stringify({ ...JSON.parse(TEXT), bundle: { ...bundle, ...changes } });
  assert.deepEqual(readBundle(text({ catalog: version("2", "ff") })), {
    ...{ name: "web-1.0", edition: "2026-10", calls: [call] },
    pins: { position: 9007199254740993n, hash: new Uint8Array(32).fill(10) },
    catalog: { position: 2n, hash: new Uint8Array(32).fill(255) },
  });
  assert.equal(readBundle(text({})).catalog, undefined);
  const cases = [
    { added: 0 },
    { pins: null },
    { pins: { position: 1, hash: "0a".repeat(32) } },
    { pins: { position: "1", hash: "0a" } },
    { calls: [{ ...call, ordinal: 0 }] },
    { calls: [{ ...call, kind: "view" }] },
    { calls: [{ ...call, params: [{ name: "n" }] }] },
    { calls: [{ ...call, result: { kind: "Interval" } }] },
  ];
  for (const changes of cases) {
    assert.throws(() => readBundle(text(changes)), DescriptorError, JSON.stringify(changes));
  }
  assert.throws(() => readBundle(TEXT), DescriptorError, "an edition's descriptor");
});

test("an error reads by the edition's descriptor, and one it lacks is malformed", () => {
  const known = edition("2026-10");
  assert.ok(known);
  const body = (value: string): Uint8Array => written((w) => w.bytes(hex(value)));
  const overloaded = known.failure(body("31 3d 40 42 0f 00 00 00 00 00"));
  assert.deepEqual(
    [overloaded.class, overloaded.reason, { ...overloaded.fields }, overloaded.unsettled],
    ["Retry", "Overloaded", { retry_after: new Duration(1_000_000n) }, false],
  );
  assert.equal(shown(overloaded.value), "313d40420f0000000000");
  const cancelled = known.failure(body("32 4e"));
  assert.deepEqual([cancelled.class, cancelled.reason], ["Rejected", "Cancelled"]);
  const shutdown = known.failure(body("31 e1 03"));
  assert.deepEqual([shutdown.reason, shutdown.unsettled], ["Shutdown", true]);
  for (const value of ["", "34 4e", "32 3b", "32 ff 7f", "32 4e 00", "31 3d 40"]) {
    assert.throws(() => known.failure(body(value)), MalformedError, value);
  }
  assert.throws(() => known.failure(hex("32 4e")), MalformedError, "no length before the value");
});
