import {
  CivilDate,
  DateTime,
  Decimal,
  Duration,
  type Fields,
  Instant,
  Period,
  Some,
  type SumType,
  Time,
  type Type,
  type Value,
  ZonedDateTime,
} from "../src/index.ts";
import { hex } from "./hex.ts";

export const TEXT: Type = { kind: "Text" };
export const I64: Type = { kind: "I64" };
export const BOOL: SumType = {
  kind: "sum",
  name: "prelude::Bool",
  ctors: [
    { tag: 1n, name: "False", fields: [] },
    { tag: 2n, name: "True", fields: [] },
  ],
};
export const UNIT: Type = { kind: "record", name: "", fields: [] };

export function option(type: Type): Type {
  return {
    kind: "sum",
    name: "prelude::Option",
    ctors: [
      { tag: 4n, name: "None", fields: [] },
      { tag: 5n, name: "Some", fields: [{ name: "value", type }] },
    ],
  };
}

/** Returns an object with no prototype, as the codec returns a record. */
export function record(fields: Fields): Fields {
  return Object.assign(Object.create(null), fields);
}

export const KEY = "000102030405060708090a0b0c0d0e0f";
export const IDENTITY: SumType = {
  kind: "sum",
  name: "app::Identity",
  ctors: [
    ["EmailPass", 1041n, "email"] as const,
    ["Google", 1042n, "gid"] as const,
  ].map(([name, tag, field]) => ({
    tag,
    name,
    fields: [
      { name: "id", type: { kind: "key", relation: "app::identities", ctors: [], value: { kind: "Uuid" } } },
      { name: "user", type: { kind: "key", relation: "app::users", ctors: [1030n], value: I64 } },
      { name: field, type: TEXT },
      ...(name === "EmailPass" ? [{ name: "hash", type: { kind: "Bytes" } as const }] : []),
    ],
  })),
};
export const G_123 = "05 67 2d 31 32 33";

const HEAD =
  'readonly id: adtb.Key<"app::identities", never, Uint8Array>; readonly user: adtb.Key<"app::users", 1030n, bigint>';
const EMAIL_PASS = `{ readonly $ctor: "EmailPass"; ${HEAD}; readonly email: string; readonly hash: Uint8Array }`;
const GOOGLE = `{ readonly $ctor: "Google"; ${HEAD}; readonly gid: string }`;

/**
 * Each type, a host value of it, its encoding and its host type, written out from the tables of the
 * specification and of the SDK's design.
 */
export const VALUES: readonly (readonly [Type, Value, string, string])[] = [
  [{ kind: "I8" }, -2, "fe", "number"],
  [{ kind: "I16" }, -2, "fe ff", "number"],
  [{ kind: "I32" }, 258, "02 01 00 00", "number"],
  [I64, -(2n ** 63n), "00 00 00 00 00 00 00 80", "bigint"],
  [{ kind: "F32" }, 1.5, "00 00 c0 3f", "number"],
  [{ kind: "F32" }, NaN, "00 00 c0 7f", "number"],
  [{ kind: "F64" }, -0.1, "9a 99 99 99 99 99 b9 bf", "number"],
  [{ kind: "F64" }, NaN, "00 00 00 00 00 00 f8 7f", "number"],
  [{ kind: "Decimal", scale: 2 }, new Decimal(-1n, 2), "ff".repeat(16), "adtb.Decimal"],
  [{ kind: "Decimal", scale: 0 }, new Decimal(2n ** 64n, 0), `${"00".repeat(8)} 01${"00".repeat(7)}`, "adtb.Decimal"],
  [TEXT, "é﻿", "05 c3 a9 ef bb bf", "string"],
  [{ kind: "Bytes" }, hex("00 ff"), "02 00 ff", "Uint8Array"],
  [{ kind: "SortKey" }, hex("07"), "01 07", "Uint8Array"],
  [{ kind: "Uuid" }, hex(KEY), KEY, "Uint8Array"],
  [{ kind: "Instant" }, new Instant(1n), "01 00 00 00 00 00 00 00", "adtb.Instant"],
  [{ kind: "Date" }, new CivilDate(-1), "ff ff ff ff", "adtb.CivilDate"],
  [{ kind: "Time" }, new Time(2n), "02 00 00 00 00 00 00 00", "adtb.Time"],
  [{ kind: "DateTime" }, new DateTime(3n), "03 00 00 00 00 00 00 00", "adtb.DateTime"],
  [
    { kind: "ZonedDateTime" },
    new ZonedDateTime(new DateTime(1n), "UTC", 3600),
    "01 00 00 00 00 00 00 00 03 55 54 43 10 0e 00 00",
    "adtb.ZonedDateTime",
  ],
  [{ kind: "Duration" }, new Duration(-1n), "ff ff ff ff ff ff ff ff", "adtb.Duration"],
  [{ kind: "Period" }, new Period(1, -1), "01 00 00 00 ff ff ff ff", "adtb.Period"],
  [UNIT, null, "", "null"],
  [BOOL, true, "02", "boolean"],
  [option(TEXT), null, "04", "string | null"],
  [option(TEXT), "a", "05 01 61", "string | null"],
  [option(option(TEXT)), new Some(null), "05 04", "adtb.Some<string | null> | null"],
  [
    option({ kind: "newtype", name: "app::N", inner: option(TEXT) }),
    null,
    "04",
    'adtb.Some<adtb.Newtype<"app::N", string | null>> | null',
  ],
  [option(UNIT), new Some(null), "05", "adtb.Some<null> | null"],
  [{ ...BOOL, ctors: BOOL.ctors.slice(1) }, true, "", "boolean"],
  [{ ...(option(TEXT) as SumType), ctors: (option(TEXT) as SumType).ctors.slice(1) }, "a", "01 61", "string | null"],
  [{ ...(option(TEXT) as SumType), ctors: (option(TEXT) as SumType).ctors.slice(0, 1) }, null, "", "null"],
  [
    IDENTITY,
    record({ $ctor: "Google", id: hex(KEY), user: 7n, gid: "g-123" }),
    `92 08 ${KEY} 07 00 00 00 00 00 00 00 ${G_123}`,
    `${EMAIL_PASS} | ${GOOGLE}`,
  ],
  [
    { kind: "sum", name: "app::Identity", ctors: IDENTITY.ctors.slice(1) },
    record({ $ctor: "Google", id: hex(KEY), user: 7n, gid: "g-123" }),
    `${KEY} 07 00 00 00 00 00 00 00 ${G_123}`,
    GOOGLE,
  ],
  [
    {
      kind: "sum",
      name: "",
      ctors: [
        { tag: 1n, name: "ByEmail", fields: [{ name: "email", type: TEXT }] },
        { tag: 2n, name: "ByGoogle", fields: [{ name: "gid", type: TEXT }] },
      ],
    },
    record({ $ctor: "ByGoogle", gid: "g-123" }),
    `02 ${G_123}`,
    '{ readonly $ctor: "ByEmail"; readonly email: string } | { readonly $ctor: "ByGoogle"; readonly gid: string }',
  ],
  [
    { ...BOOL, name: "", ctors: BOOL.ctors.map((c) => ({ ...c, name: `Is${c.name}` })) },
    "IsTrue",
    "02",
    '"IsFalse" | "IsTrue"',
  ],
  [
    {
      kind: "record",
      name: "",
      fields: [
        { name: "name", type: TEXT },
        { name: "logins", type: { kind: "set", element: TEXT } },
      ],
    },
    record({ name: "ann", logins: ["g-123", "a@example.com"] }),
    `03 61 6e 6e 02 ${G_123} 0d 61 40 65 78 61 6d 70 6c 65 2e 63 6f 6d`,
    '{ readonly name: string; readonly logins: readonly string[] }',
  ],
];
