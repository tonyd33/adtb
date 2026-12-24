import assert from "node:assert/strict";
import { test } from "node:test";

import { whole, written } from "../../src/bytes.ts";
import { EDITIONS } from "../../src/edition.ts";
import { EncodeError, MalformedError } from "../../src/errors.ts";
import { type Type, readType, writeType } from "../../src/types.ts";
import { type Codec, Decimal, type Fields, Time, type Value } from "../../src/value.ts";
import { hex, shown } from "../hex.ts";
import { BOOL, G_123, I64, IDENTITY, KEY, TEXT, UNIT, VALUES, option } from "../values.ts";

const [edition] = EDITIONS;
assert.ok(edition);
const codec: Codec = edition.codec;

/** A record no schema has: its field is a name every object gives a meaning. */
const PROTO: readonly [Type, Value, string] = [
  { kind: "record", name: "R", fields: [{ name: "__proto__", type: I64 }] },
  ownProto(),
  `01${"00".repeat(7)}`,
];

function ownProto(): Fields {
  const out = Object.create(null);
  out["__proto__"] = 1n;
  return out;
}

test("each type's value reads and writes as the specification lays it out", () => {
  for (const [type, value, bytes] of [...VALUES, PROTO]) {
    const what = JSON.stringify(type, (_, v) => (typeof v === "bigint" ? `${v}` : v));
    assert.equal(shown(written((w) => codec.encode(type, value, w))), shown(hex(bytes)), what);
    assert.deepEqual(whole(hex(bytes), (r) => codec.decode(type, r)), value, what);
  }
});

test("a set is written in ascending order of its encodings, whatever order it is given", () => {
  const set: Type = { kind: "set", element: TEXT };
  const bytes = written((w) => codec.encode(set, ["b", "aa", "a"], w));
  assert.equal(shown(bytes), shown(hex("03 01 61 01 62 02 61 61")));
});

test("bytes that are no canonical value of their type are malformed", () => {
  const set: Type = { kind: "set", element: TEXT };
  const cases: readonly (readonly [string, Type, string])[] = [
    ["a value cut short", I64, "00 00 00 00 00 00 00"],
    ["bytes left over", { kind: "I8" }, "00 00"],
    ["-0 as an F32", { kind: "F32" }, "00 00 00 80"],
    ["-0 as an F64", { kind: "F64" }, "00 00 00 00 00 00 00 80"],
    ["a NaN with another payload", { kind: "F32" }, "01 00 c0 7f"],
    ["a NaN with its sign set", { kind: "F64" }, "00 00 00 00 00 00 f8 ff"],
    ["text not in NFC", TEXT, "03 65 cc 81"],
    ["text not in UTF-8", TEXT, "01 ff"],
    ["a length not in its shortest form", TEXT, "81 00 61"],
    ["a length past the bytes", TEXT, "02 61"],
    ["a length of 11 bytes", TEXT, `${"80".repeat(10)} 00`],
    ["a length past 64 bits", TEXT, `${"ff".repeat(9)} 02`],
    ["a tag the sum lacks", IDENTITY, `90 08 ${KEY} 07 00 00 00 00 00 00 00 ${G_123}`],
    ["a tag Bool lacks", BOOL, "03"],
    ["a set out of order", set, "02 01 62 01 61"],
    ["a set holding an element twice", set, "02 01 61 01 61"],
    ["a set counting more elements than bytes", set, "ff ff ff ff ff ff ff ff ff 01 01 61"],
    ["two elements of no bytes", { kind: "set", element: UNIT }, "02"],
  ];
  for (const [what, type, bytes] of cases) {
    const read = (): Value => whole(hex(bytes), (r) => codec.decode(type, r));
    assert.throws(read, MalformedError, what);
  }
});

test("a host value that is none of its type is refused before it is sent", () => {
  const r: Type = { kind: "record", name: "", fields: [{ name: "a", type: I64 }] };
  const cases: readonly (readonly [string, Type, Value])[] = [
    ["an I8 out of range", { kind: "I8" }, 128],
    ["a fraction as an I32", { kind: "I32" }, 0.5],
    ["a number as an I64", I64, 1],
    ["an I64 out of range", I64, 2n ** 63n],
    ["a double no F32 holds", { kind: "F32" }, 0.1],
    ["-0", { kind: "F64" }, -0],
    ["a decimal of another scale", { kind: "Decimal", scale: 2 }, new Decimal(1n, 1)],
    ["a decimal past 128 bits", { kind: "Decimal", scale: 0 }, new Decimal(2n ** 127n, 0)],
    ["text not in NFC", TEXT, "é"],
    ["a lone surrogate", TEXT, "\ud800"],
    ["a uuid of 15 bytes", { kind: "Uuid" }, new Uint8Array(15)],
    ["a time as an instant", { kind: "Instant" }, new Time(1n)],
    ["a field missing", r, {}],
    ["a field too many", r, { a: 1n, b: 1n }],
    ["a constructor the sum lacks", IDENTITY, { $ctor: "Apple" }],
    ["a string as a Bool", BOOL, "True"],
    ["false as True alone", { ...BOOL, ctors: BOOL.ctors.slice(1) }, false],
    ["an inner option with no Some", option(option(TEXT)), "a"],
    ["an element twice", { kind: "set", element: TEXT }, ["a", "a"]],
  ];
  for (const [what, type, value] of cases) {
    assert.throws(() => written((w) => codec.encode(type, value, w)), EncodeError, what);
  }
});

test("a value written past the writer's first bytes is the one written alone", () => {
  for (const [type, value] of VALUES) {
    const alone = shown(written((w) => codec.encode(type, value, w)));
    for (let before = 0; before <= 64; before++) {
      const bytes = written((w) => {
        w.fixed(new Uint8Array(before));
        codec.encode(type, value, w);
      });
      assert.equal(shown(bytes.subarray(before)), alone, `${type.kind} after ${before} bytes`);
    }
  }
});

/** Descriptors and what they describe, written out from the specification's table. */
const DESCRIPTORS: readonly (readonly [string, Type])[] = [
  ["01", { kind: "I8" }],
  ["02", { kind: "I16" }],
  ["03", { kind: "I32" }],
  ["04", I64],
  ["05", { kind: "F32" }],
  ["06", { kind: "F64" }],
  ["07 02", { kind: "Decimal", scale: 2 }],
  ["08", TEXT],
  ["09", { kind: "Bytes" }],
  ["0a", { kind: "Instant" }],
  ["0b", { kind: "Date" }],
  ["0c", { kind: "Time" }],
  ["0d", { kind: "DateTime" }],
  ["0e", { kind: "ZonedDateTime" }],
  ["0f", { kind: "Duration" }],
  ["10", { kind: "Period" }],
  ["11", { kind: "SortKey" }],
  ["12", { kind: "Uuid" }],
  ["20 00 00", UNIT],
  ["20 01 52 01 01 61 08", { kind: "record", name: "R", fields: [{ name: "a", type: TEXT }] }],
  [
    "21 00 02 01 01 41 00 02 01 42 01 01 62 04",
    {
      kind: "sum",
      name: "",
      ctors: [
        { tag: 1n, name: "A", fields: [] },
        { tag: 2n, name: "B", fields: [{ name: "b", type: I64 }] },
      ],
    },
  ],
  ["22 08", { kind: "set", element: TEXT }],
  ["23 01 72 01 92 08 12", { kind: "key", relation: "r", ctors: [1042n], value: { kind: "Uuid" } }],
  ["24 01 4e 08", { kind: "newtype", name: "N", inner: TEXT }],
];

test("each type descriptor reads and writes as the specification's table states", () => {
  for (const [bytes, type] of DESCRIPTORS) {
    assert.deepEqual(whole(hex(bytes), (r) => readType(r)), type, bytes);
    assert.equal(shown(written((w) => writeType(w, type))), shown(hex(bytes)));
  }
});

test("a descriptor the table lacks, or nested past 256 levels, is malformed", () => {
  assert.equal(whole(hex("22".repeat(255), "08"), (r) => readType(r)).kind, "set");
  const cases = [
    "22".repeat(256) + "08",
    "24 00".repeat(256) + "08",
    "00",
    "13",
    "25",
    "07 80 02",
    "21 00 00",
    "21 00 02 01 01 41 00 01 01 42 00",
    "20 00 02 01 61 08 01 61 08",
    "20 00 ff ff ff ff 0f",
  ];
  for (const bytes of cases) {
    assert.throws(() => whole(hex(bytes), (r) => readType(r)), MalformedError, bytes);
  }
});
