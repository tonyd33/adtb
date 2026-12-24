import { written } from "../../src/bytes.ts";
import type { Field, Type } from "../../src/types.ts";
import type {
  CivilDate,
  Codec,
  DateTime,
  Decimal,
  Duration,
  Fields,
  Instant,
  Period,
  Time,
  Value,
  ZonedDateTime,
} from "../../src/value.ts";
import { shown } from "../hex.ts";

export type Json =
  | null
  | boolean
  | number
  | string
  | readonly Json[]
  | { readonly [key: string]: Json };

/** Returns the bits of `value` in hexadecimal, every NaN as the one a value's encoding holds. */
function bits(value: number, bytes: 4 | 8): string {
  if (Number.isNaN(value)) return bytes === 4 ? "7fc00000" : "7ff8000000000000";
  const view = new DataView(new ArrayBuffer(bytes));
  if (bytes === 4) view.setFloat32(0, value);
  else view.setFloat64(0, value);
  return shown(new Uint8Array(view.buffer));
}

/** Returns the value JSON of a trace for `value`, a host value of `type`. */
export function render(codec: Codec, type: Type, value: Value): Json {
  const named = (fields: readonly Field[], held: Fields): Json =>
    Object.fromEntries(
      fields.map((f) => [f.name, render(codec, f.type, held[f.name] as Value)]),
    );
  switch (type.kind) {
    case "I8":
    case "I16":
    case "I32":
      return value as number;
    case "Text":
      return value as string;
    case "I64":
      return String(value as bigint);
    case "F32":
      return bits(value as number, 4);
    case "F64":
      return bits(value as number, 8);
    case "Decimal":
      return String((value as Decimal).unscaled);
    case "Bytes":
    case "SortKey":
    case "Uuid":
      return shown(value as Uint8Array);
    case "Date":
      return (value as CivilDate).days;
    case "Instant":
    case "Time":
    case "DateTime":
    case "Duration":
      return String((value as Instant | Time | DateTime | Duration).micros);
    case "ZonedDateTime": {
      const { local, zone, offset } = value as ZonedDateTime;
      return { local: String(local.micros), zone, offset };
    }
    case "Period": {
      const { months, days } = value as Period;
      return { months, days };
    }
    case "record":
      return named(type.fields, (value ?? {}) as Fields);
    case "sum": {
      const { ctor, fields } = codec.chosen(type, value);
      return { ctor: ctor.name, fields: named(ctor.fields, fields) };
    }
    case "set":
      return (value as readonly Value[]).map((v) => render(codec, type.element, v));
    case "key":
      return render(codec, type.value, value);
    case "newtype":
      return render(codec, type.inner, value);
  }
}

/** Returns the encoding of `value`, a host value of `type`. */
export function encoded(codec: Codec, type: Type, value: Value): Uint8Array {
  return written((w) => codec.encode(type, value, w));
}
