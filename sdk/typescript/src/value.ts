import { type Reader, Writer, compareBytes } from "./bytes.ts";
import { DescriptorError, EncodeError, MalformedError, located } from "./errors.ts";
import { CTOR, type Ctor, type Field, type SumType, type Type } from "./types.ts";

/** An exact decimal: `unscaled` times ten to the power of minus `scale`. */
export class Decimal {
  readonly unscaled: bigint;
  readonly scale: number;

  constructor(unscaled: bigint, scale: number) {
    this.unscaled = unscaled;
    this.scale = scale;
  }
}

/** Microseconds since 1970-01-01T00:00:00Z on the smeared time scale. */
export class Instant {
  readonly micros: bigint;

  constructor(micros: bigint) {
    this.micros = micros;
  }
}

/** Days since 1970-01-01. */
export class CivilDate {
  readonly days: number;

  constructor(days: number) {
    this.days = days;
  }
}

/** Microseconds since midnight. */
export class Time {
  readonly micros: bigint;

  constructor(micros: bigint) {
    this.micros = micros;
  }
}

/** Microseconds since 1970-01-01T00:00:00 civil. */
export class DateTime {
  readonly micros: bigint;

  constructor(micros: bigint) {
    this.micros = micros;
  }
}

/** A civil date and time in the IANA zone `zone`, `offset` seconds from UTC. */
export class ZonedDateTime {
  readonly local: DateTime;
  readonly zone: string;
  readonly offset: number;

  constructor(local: DateTime, zone: string, offset: number) {
    this.local = local;
    this.zone = zone;
    this.offset = offset;
  }
}

export class Duration {
  readonly micros: bigint;

  constructor(micros: bigint) {
    this.micros = micros;
  }
}

export class Period {
  readonly months: number;
  readonly days: number;

  constructor(months: number, days: number) {
    this.months = months;
    this.days = days;
  }
}

/** A present value of an `Option` whose own value may be `null`. */
export class Some<T> {
  readonly value: T;

  constructor(value: T) {
    this.value = value;
  }
}

/** The fields of a record by name, or of a constructor with its name under `$ctor`. */
export interface Fields {
  readonly [name: string]: Value;
}

/** A host value of any wire type. */
export type Value =
  | null
  | boolean
  | number
  | bigint
  | string
  | Uint8Array
  | Decimal
  | Instant
  | CivilDate
  | Time
  | DateTime
  | ZonedDateTime
  | Duration
  | Period
  | Some<Value>
  | readonly Value[]
  | Fields;

/** A constructor's name and its fields. */
export interface Variant {
  readonly ctor: string;
  readonly fields: Fields;
}

/** The constructor a host value is of. */
export interface Chosen {
  readonly ctor: Ctor;
  /** The host value of each field of `ctor` by name, beside the key `$ctor` where the value has it. */
  readonly fields: Fields;
}

/** The constructor ids of the prelude sums that have host types of their own. */
export interface Prelude {
  readonly False: bigint;
  readonly True: bigint;
  readonly None: bigint;
  readonly Some: bigint;
}

/** Which host values a sum has, by its constructors. */
export type SumForm =
  | { readonly form: "bool" | "literals" | "objects" }
  /** `held` is the type of the value `Some` holds, undefined when the sum lists `None` alone. */
  | { readonly form: "option"; readonly held: Type | undefined };

const NAN_32 = 0x7fc0_0000;
const NAN_64 = 0x7ff8_0000_0000_0000n;

/** Reads and writes values of a type by the type alone, given the prelude's constructor ids. */
export class Codec {
  readonly prelude: Prelude;

  constructor(prelude: Prelude) {
    this.prelude = prelude;
  }

  /** Returns whether `type` is the prelude sum of the ids `a` and `b`, or one constructor of it. */
  #is(type: SumType, a: bigint, b: bigint): boolean {
    // An anonymous sum numbers its constructors from 1, as the prelude does.
    return type.name !== "" && type.ctors.every((c) => c.tag === a || c.tag === b);
  }

  /** Returns the form of the host values of `type`. */
  form(type: SumType): SumForm {
    const { False, True, None, Some } = this.prelude;
    if (this.#is(type, False, True)) return { form: "bool" };
    if (this.#is(type, None, Some)) {
      const some = type.ctors.find((c) => c.tag === Some);
      if (some === undefined || some.fields.length === 1) {
        return { form: "option", held: some?.fields[0]?.type };
      }
    }
    return { form: type.ctors.every((c) => c.fields.length === 0) ? "literals" : "objects" };
  }

  /** Returns whether `null` is a host value of `type`. */
  nullable(type: Type): boolean {
    switch (type.kind) {
      case "record":
        return type.name === "" && type.fields.length === 0;
      case "sum":
        return this.form(type).form === "option";
      case "key":
        return this.nullable(type.value);
      case "newtype":
        return this.nullable(type.inner);
      default:
        return false;
    }
  }

  /** Returns the host value of `type` that `r` holds next. */
  decode(type: Type, r: Reader): Value {
    switch (type.kind) {
      case "I8":
        return r.i8();
      case "I16":
        return r.i16();
      case "I32":
        return r.i32();
      case "I64":
        return r.i64();
      case "F32":
        return float32(r.u32());
      case "F64":
        return float64(r.u64());
      case "Decimal":
        return new Decimal(r.i128(), type.scale);
      case "Text":
        return r.text();
      case "Bytes":
      case "SortKey":
        return r.bytes();
      case "Uuid":
        return r.fixed(16);
      case "Instant":
        return new Instant(r.i64());
      case "Date":
        return new CivilDate(r.i32());
      case "Time":
        return new Time(r.i64());
      case "DateTime":
        return new DateTime(r.i64());
      case "ZonedDateTime":
        return new ZonedDateTime(new DateTime(r.i64()), r.text(), r.i32());
      case "Duration":
        return new Duration(r.i64());
      case "Period":
        return new Period(r.i32(), r.i32());
      case "record":
        return this.nullable(type) ? null : this.#fields(type.fields, r, {});
      case "sum":
        return this.#sum(type, r);
      case "set": {
        let last: Uint8Array | undefined;
        return r.list(() => {
          const start = r.at;
          const value = this.decode(type.element, r);
          const encoded = r.since(start);
          if (last !== undefined && compareBytes(last, encoded) >= 0) {
            throw new MalformedError("a set's elements are not in ascending order");
          }
          last = encoded;
          return value;
        });
      }
      case "key":
        return this.decode(type.value, r);
      case "newtype":
        return this.decode(type.inner, r);
    }
  }

  #fields(fields: readonly Field[], r: Reader, first: Fields): Fields {
    const out: { [name: string]: Value } = Object.assign(Object.create(null), first);
    for (const f of fields) out[f.name] = this.decode(f.type, r);
    return out;
  }

  #read(type: SumType, r: Reader): Ctor {
    const [only] = type.ctors;
    if (only !== undefined && type.ctors.length === 1) return only;
    const tag = r.uvarint();
    const ctor = type.ctors.find((c) => c.tag === tag);
    if (ctor === undefined) {
      throw new MalformedError(`the sum ${JSON.stringify(type.name)} has no constructor ${tag}`);
    }
    return ctor;
  }

  #sum(type: SumType, r: Reader): Value {
    const ctor = this.#read(type, r);
    const as = this.form(type);
    switch (as.form) {
      case "bool":
        return ctor.tag === this.prelude.True;
      case "option": {
        if (ctor.tag === this.prelude.None || as.held === undefined) return null;
        const value = this.decode(as.held, r);
        return this.nullable(as.held) ? new Some(value) : value;
      }
      case "literals":
        return ctor.name;
      case "objects":
        return this.#fields(ctor.fields, r, { [CTOR]: ctor.name });
    }
  }

  /** Returns the constructor and fields of the value of `type` that `r` holds next. */
  variant(type: SumType, r: Reader): Variant {
    const ctor = this.#read(type, r);
    return { ctor: ctor.name, fields: this.#fields(ctor.fields, r, {}) };
  }

  /** Append `value`, a host value of `type`, throwing an EncodeError when it is none. */
  encode(type: Type, value: Value, w: Writer): void {
    switch (type.kind) {
      case "I8":
        return w.i8(value as number);
      case "I16":
        return w.i16(value as number);
      case "I32":
        return w.i32(value as number);
      case "I64":
        return w.i64(value as bigint);
      case "F32": {
        const n = finite(value);
        if (!Number.isNaN(n) && Math.fround(n) !== n) {
          throw new EncodeError("a float is no F32: round it with Math.fround");
        }
        const bits = new DataView(new ArrayBuffer(4));
        bits.setFloat32(0, n);
        return w.u32(Number.isNaN(n) ? NAN_32 : bits.getUint32(0));
      }
      case "F64": {
        const n = finite(value);
        const bits = new DataView(new ArrayBuffer(8));
        bits.setFloat64(0, n);
        return w.u64(Number.isNaN(n) ? NAN_64 : bits.getBigUint64(0));
      }
      case "Decimal": {
        const d = of(Decimal, value);
        if (d.scale !== type.scale) {
          throw new EncodeError(`a decimal has another scale than ${type.scale}`);
        }
        return w.i128(d.unscaled);
      }
      case "Text":
        return w.text(value as string);
      case "Bytes":
      case "SortKey":
        return w.bytes(of(Uint8Array, value));
      case "Uuid": {
        const bytes = of(Uint8Array, value);
        if (bytes.length !== 16) throw new EncodeError("a uuid is no 16 bytes");
        return w.fixed(bytes);
      }
      case "Instant":
        return w.i64(of(Instant, value).micros);
      case "Date":
        return w.i32(of(CivilDate, value).days);
      case "Time":
        return w.i64(of(Time, value).micros);
      case "DateTime":
        return w.i64(of(DateTime, value).micros);
      case "ZonedDateTime": {
        const z = of(ZonedDateTime, value);
        w.i64(of(DateTime, z.local).micros);
        w.text(z.zone);
        return w.i32(z.offset);
      }
      case "Duration":
        return w.i64(of(Duration, value).micros);
      case "Period": {
        const p = of(Period, value);
        w.i32(p.months);
        return w.i32(p.days);
      }
      case "record":
        if (this.nullable(type)) {
          if (value !== null) throw new EncodeError("the value of () is null");
          return;
        }
        return this.#write(type.fields, value, [], w);
      case "sum":
        return this.#choose(type, value, w);
      case "set": {
        if (!Array.isArray(value)) throw new EncodeError("a set is no array");
        const elements = (value as readonly Value[])
          .map((v, i) => {
            const e = new Writer();
            try {
              this.encode(type.element, v, e);
            } catch (why) {
              throw located(why, `the element ${i}`);
            }
            return e.done();
          })
          .sort(compareBytes);
        elements.forEach((e, i) => {
          const last = elements[i - 1];
          if (last !== undefined && compareBytes(last, e) === 0) {
            throw new EncodeError("a set holds one element twice");
          }
        });
        return w.list(elements, (e) => w.fixed(e));
      }
      case "key":
        return this.encode(type.value, value, w);
      case "newtype":
        return this.encode(type.inner, value, w);
    }
  }

  /** Append the fields of `value`, an object of exactly `fields` and the keys `beside`. */
  #write(
    fields: readonly Field[],
    value: Value,
    beside: readonly string[],
    w: Writer,
  ): void {
    if (typeof value !== "object" || value === null || Array.isArray(value)) {
      throw new EncodeError("a record is no object");
    }
    const held = value as Fields;
    const known = new Set([...beside, ...fields.map((f) => f.name)]);
    for (const name of Object.keys(held)) {
      if (!known.has(name)) throw new EncodeError("a record holds a field its type lacks");
    }
    for (const f of fields) {
      const field = Object.hasOwn(held, f.name) ? held[f.name] : undefined;
      if (field === undefined) throw new EncodeError(`the field ${f.name} is missing`);
      try {
        this.encode(f.type, field, w);
      } catch (why) {
        throw located(why, `the field ${f.name}`);
      }
    }
  }

  #choose(type: SumType, value: Value, w: Writer): void {
    const { ctor, fields } = this.chosen(type, value);
    if (type.ctors.length > 1) w.uvarint(ctor.tag);
    this.#write(ctor.fields, fields, [CTOR], w);
  }

  /** Returns the constructor of `type` that `value` is of, throwing an EncodeError when it is none. */
  chosen(type: SumType, value: Value): Chosen {
    const { False, True, None } = this.prelude;
    switch (this.form(type).form) {
      case "bool":
        if (typeof value !== "boolean") throw new EncodeError("the value is no boolean");
        return { ctor: picked(type, (c) => c.tag === (value ? True : False)), fields: {} };
      case "option": {
        const ctor = picked(type, (c) => (c.tag === None) === (value === null));
        const [held] = ctor.fields;
        if (ctor.tag === None || held === undefined) return { ctor, fields: {} };
        const inner = this.nullable(held.type) ? of(Some<Value>, value).value : value;
        return { ctor, fields: { [held.name]: inner } };
      }
      case "literals":
        return { ctor: picked(type, (c) => c.name === value), fields: {} };
      case "objects": {
        const object = typeof value === "object" && value !== null && Object.hasOwn(value, CTOR);
        const name = object ? (value as Fields)[CTOR] : undefined;
        return { ctor: picked(type, (c) => c.name === name), fields: value as Fields };
      }
    }
  }
}

/** Returns the constructor of `type` that `is` picks. */
function picked(type: SumType, is: (ctor: Ctor) => boolean): Ctor {
  const ctor = type.ctors.find(is);
  if (ctor === undefined) {
    throw new EncodeError(`the sum ${JSON.stringify(type.name)} has no such constructor`);
  }
  return ctor;
}

function of<T>(cls: abstract new (...args: never[]) => T, value: unknown): T {
  if (!(value instanceof cls)) throw new EncodeError(`the value is no ${cls.name}`);
  return value;
}

/** Returns the float `value`, refusing -0, which has no encoding. */
function finite(value: Value): number {
  if (typeof value !== "number") throw new EncodeError("the value is no float");
  if (Object.is(value, -0)) throw new EncodeError("-0 has no encoding");
  return value;
}

function float32(bits: number): number {
  const view = new DataView(new ArrayBuffer(4));
  view.setUint32(0, bits);
  return canonical(view.getFloat32(0), bits === NAN_32);
}

function float64(bits: bigint): number {
  const view = new DataView(new ArrayBuffer(8));
  view.setBigUint64(0, bits);
  return canonical(view.getFloat64(0), bits === NAN_64);
}

function canonical(n: number, quiet: boolean): number {
  if ((Number.isNaN(n) && !quiet) || Object.is(n, -0)) {
    throw new MalformedError("a float is not canonical");
  }
  return n;
}

/** Returns the prelude whose ids the descriptor keys `bool` and `option` give. */
export function prelude(id: (sum: "bool" | "option", ctor: string) => bigint): Prelude {
  const out = {
    False: id("bool", "False"),
    True: id("bool", "True"),
    None: id("option", "None"),
    Some: id("option", "Some"),
  };
  if (new Set(Object.values(out)).size !== 4) {
    throw new DescriptorError("two constructors of the prelude have one id");
  }
  return out;
}

