import { type Reader, type Writer } from "./bytes.ts";
import { DescriptorError, EncodeError, MalformedError } from "./errors.ts";

/** The first byte of the descriptor of each type that is that byte alone. */
const BASE = {
  I8: 0x01,
  I16: 0x02,
  I32: 0x03,
  I64: 0x04,
  F32: 0x05,
  F64: 0x06,
  Text: 0x08,
  Bytes: 0x09,
  Instant: 0x0a,
  Date: 0x0b,
  Time: 0x0c,
  DateTime: 0x0d,
  ZonedDateTime: 0x0e,
  Duration: 0x0f,
  Period: 0x10,
  SortKey: 0x11,
  Uuid: 0x12,
} as const;

const DECIMAL = 0x07;
const RECORD = 0x20;
const SUM = 0x21;
const SET = 0x22;
const KEY = 0x23;
const NEWTYPE = 0x24;

/** The deepest a type nests, the outermost at level 1. */
export const DEPTH = 256;

export type BaseKind = keyof typeof BASE;

const BASE_KINDS = Object.keys(BASE) as BaseKind[];

interface Of<T> {
  readonly name: string;
  readonly type: T;
}

export type Field = Of<Type>;

export interface Ctor {
  readonly tag: bigint;
  readonly name: string;
  readonly fields: readonly Field[];
}

/**
 * A type a declared type is applied to, as its descriptor states it: which type it is, a declared one
 * by its name, its own arguments and its constructors, and never what it holds.
 */
export type Argument =
  | { readonly kind: BaseKind }
  | { readonly kind: "Decimal"; readonly scale: number }
  /** An anonymous record. */
  | { readonly kind: "record"; readonly fields: readonly Of<Argument>[] }
  /** An anonymous sum. */
  | {
      readonly kind: "sum";
      readonly ctors: readonly (Omit<Ctor, "fields"> & { readonly fields: readonly Of<Argument>[] })[];
    }
  | { readonly kind: "set"; readonly element: Argument }
  /** A key, `ctors` the names of the constructors it names, null for every one. */
  | { readonly kind: "key"; readonly relation: string; readonly ctors: readonly string[] | null }
  /** The tags of a sum. */
  | { readonly kind: "tag"; readonly of: Argument }
  /** A declared type, `ctors` the names of the constructors its values are of, null for every one. */
  | {
      readonly kind: "declared";
      readonly name: string;
      readonly args: readonly Argument[];
      readonly ctors: readonly string[] | null;
    };

/** What a type states of the declared type it is. */
interface Applied {
  /** The type arguments, absent from a type a server sent, which states none. */
  readonly args?: readonly Argument[];
}

export interface RecordType extends Applied {
  readonly kind: "record";
  /** Empty for an anonymous record. */
  readonly name: string;
  readonly fields: readonly Field[];
}

export interface SumType extends Applied {
  readonly kind: "sum";
  /** Empty for an anonymous sum. */
  readonly name: string;
  readonly ctors: readonly Ctor[];
}

/** The type a value is encoded at. */
export type Type =
  | { readonly kind: BaseKind }
  | { readonly kind: "Decimal"; readonly scale: number }
  | RecordType
  | SumType
  | { readonly kind: "set"; readonly element: Type }
  | {
      readonly kind: "key";
      readonly relation: string;
      readonly ctors: readonly bigint[];
      readonly value: Type;
    }
  | ({ readonly kind: "newtype"; readonly name: string; readonly inner: Type } & Applied);

/** The key of a host value that names its constructor. */
export const CTOR = "$ctor";

/** Returns why no host object holds `fields` by name, if none does. */
function unnameable(fields: readonly Of<unknown>[]): string | undefined {
  const names = new Set<string>([CTOR]);
  for (const f of fields) {
    if (names.has(f.name)) return "two fields have one name";
    names.add(f.name);
  }
  return undefined;
}

/** Returns why `ctors` are not the constructors of a sum, if they are not. */
function unsummable(ctors: readonly Omit<Ctor, "fields">[]): string | undefined {
  if (ctors.length === 0) return "a sum lists no constructor";
  if (new Set(ctors.map((c) => c.tag)).size !== ctors.length) return "a sum lists one tag twice";
  if (new Set(ctors.map((c) => c.name)).size !== ctors.length) return "a sum lists one name twice";
  return undefined;
}

/** Returns the type the descriptor `r` holds next describes. */
export function readType(r: Reader, depth = 1): Type {
  if (depth > DEPTH) throw new MalformedError(`a type nests deeper than ${DEPTH} levels`);
  const refused = (why: string | undefined): void => {
    if (why !== undefined) throw new MalformedError(why);
  };
  const fields = (): Field[] => {
    const out = r.list(() => ({ name: r.text(), type: readType(r, depth + 1) }));
    refused(unnameable(out));
    return out;
  };
  const code = r.u8();
  const base = BASE_KINDS.find((k) => BASE[k] === code);
  if (base !== undefined) return { kind: base };
  switch (code) {
    case DECIMAL: {
      const scale = r.uvarint();
      if (scale > 255n) throw new MalformedError(`a decimal has the scale ${scale}`);
      return { kind: "Decimal", scale: Number(scale) };
    }
    case RECORD:
      return { kind: "record", name: r.text(), fields: fields() };
    case SUM: {
      const name = r.text();
      const ctors = r.list(() => ({ tag: r.uvarint(), name: r.text(), fields: fields() }));
      refused(unsummable(ctors));
      return { kind: "sum", name, ctors };
    }
    case SET:
      return { kind: "set", element: readType(r, depth + 1) };
    case KEY: {
      const relation = r.text();
      const ctors = r.list(() => r.uvarint());
      return { kind: "key", relation, ctors, value: readType(r, depth + 1) };
    }
    case NEWTYPE:
      return { kind: "newtype", name: r.text(), inner: readType(r, depth + 1) };
    default:
      throw new MalformedError(`a type descriptor starts with 0x${code.toString(16)}`);
  }
}

/** Append the descriptor of `type`. */
export function writeType(w: Writer, type: Type, depth = 1): void {
  if (depth > DEPTH) throw new EncodeError(`a type nests deeper than ${DEPTH} levels`);
  const fields = (all: readonly Field[]): void => {
    w.list(all, (f) => {
      w.text(f.name);
      writeType(w, f.type, depth + 1);
    });
  };
  switch (type.kind) {
    case "Decimal":
      w.u8(DECIMAL);
      w.uvarint(type.scale);
      return;
    case "record":
      w.u8(RECORD);
      w.text(type.name);
      fields(type.fields);
      return;
    case "sum":
      w.u8(SUM);
      w.text(type.name);
      w.list(type.ctors, (c) => {
        w.uvarint(c.tag);
        w.text(c.name);
        fields(c.fields);
      });
      return;
    case "set":
      w.u8(SET);
      writeType(w, type.element, depth + 1);
      return;
    case "key":
      w.u8(KEY);
      w.text(type.relation);
      w.list(type.ctors, (c) => w.uvarint(c));
      writeType(w, type.value, depth + 1);
      return;
    case "newtype":
      w.u8(NEWTYPE);
      w.text(type.name);
      writeType(w, type.inner, depth + 1);
      return;
    default:
      w.u8(BASE[type.kind]);
  }
}

export type Json = { readonly [key: string]: unknown };

/** Returns the members of the JSON object `json`, refusing one whose keys are not exactly `keys`. */
export function keyed(json: unknown, keys: readonly string[], what: string): Json {
  if (typeof json !== "object" || json === null || Array.isArray(json)) {
    throw new DescriptorError(`${what} is no object`);
  }
  if (Object.keys(json).length !== keys.length || !keys.every((k) => Object.hasOwn(json, k))) {
    throw new DescriptorError(`${what} does not hold the keys ${keys.join(", ")} alone`);
  }
  return json as Json;
}

export function textOf(json: unknown, what: string): string {
  if (typeof json !== "string") throw new DescriptorError(`${what} is no string`);
  return json;
}

/** Returns the integer the decimal string `json` spells. */
export function decimalOf(json: unknown, what: string): bigint {
  const text = textOf(json, what);
  if (!/^(0|[1-9][0-9]{0,19})$/.test(text)) {
    throw new DescriptorError(`${what} is no decimal string`);
  }
  return BigInt(text);
}

export function arrayOf<T>(json: unknown, what: string, read: (json: unknown) => T): T[] {
  if (!Array.isArray(json)) throw new DescriptorError(`${what} is no array`);
  return json.map(read);
}

function refused(why: string | undefined): void {
  if (why !== undefined) throw new DescriptorError(why);
}

/** Returns the members beside `kind` of the type or argument `json`, `keys` alone. */
function only(json: unknown, ...keys: string[]): Json {
  return keyed(json, ["kind", ...keys], `type ${String(kindOf(json))}`);
}

export function kindOf(json: unknown): unknown {
  return typeof json === "object" && json !== null && "kind" in json ? json.kind : undefined;
}

/** Returns the type `json` states when it holds no other. */
function baseOf(
  json: unknown,
): { readonly kind: BaseKind } | { readonly kind: "Decimal"; readonly scale: number } | undefined {
  const base = BASE_KINDS.find((k) => k === kindOf(json));
  if (base !== undefined) {
    only(json);
    return { kind: base };
  }
  if (kindOf(json) !== "Decimal") return undefined;
  const { scale } = only(json, "scale");
  if (typeof scale !== "number" || !Number.isInteger(scale) || scale < 0 || scale > 255) {
    throw new DescriptorError("a decimal's scale is no integer from 0 to 255");
  }
  return { kind: "Decimal", scale };
}

/** Returns the fields `json` states, the type of each read by `read`. */
function fieldsOf<T>(json: unknown, read: (json: unknown) => T): Of<T>[] {
  const out = arrayOf(json, "fields", (f) => {
    const field = keyed(f, ["name", "type"], "a field");
    return { name: textOf(field["name"], "a name"), type: read(field["type"]) };
  });
  refused(unnameable(out));
  return out;
}

/** Returns the constructors `json` states, the type of each field read by `read`. */
function ctorsOf<T>(
  json: unknown,
  read: (json: unknown) => T,
): { readonly tag: bigint; readonly name: string; readonly fields: Of<T>[] }[] {
  const out = arrayOf(json, "ctors", (c) => {
    const ctor = keyed(c, ["tag", "name", "fields"], "a constructor");
    return {
      tag: decimalOf(ctor["tag"], "a tag"),
      name: textOf(ctor["name"], "a name"),
      fields: fieldsOf(ctor["fields"], read),
    };
  });
  refused(unsummable(out));
  return out;
}

/** Returns the type the JSON form `json` of a descriptor describes. */
export function typeOfJson(json: unknown, depth = 1): Type {
  if (depth > DEPTH) throw new DescriptorError(`a type nests deeper than ${DEPTH} levels`);
  const below = (json: unknown): Type => typeOfJson(json, depth + 1);
  const args = (json: unknown): Argument[] =>
    arrayOf(json, "args", (a) => argumentOf(a, depth + 1));
  const base = baseOf(json);
  if (base !== undefined) return base;
  const kind = kindOf(json);
  switch (kind) {
    case "record": {
      const all = only(json, "name", "args", "fields");
      const name = textOf(all["name"], "a name");
      return { kind, name, args: args(all["args"]), fields: fieldsOf(all["fields"], below) };
    }
    case "sum": {
      const all = only(json, "name", "args", "ctors");
      const name = textOf(all["name"], "a name");
      return { kind, name, args: args(all["args"]), ctors: ctorsOf(all["ctors"], below) };
    }
    case "set":
      return { kind, element: below(only(json, "element")["element"]) };
    case "key": {
      const all = only(json, "relation", "ctors", "value");
      return {
        kind,
        relation: textOf(all["relation"], "a relation"),
        ctors: arrayOf(all["ctors"], "ctors", (c) => decimalOf(c, "a constructor id")),
        value: below(all["value"]),
      };
    }
    case "newtype": {
      const all = only(json, "name", "args", "inner");
      const name = textOf(all["name"], "a name");
      return { kind, name, args: args(all["args"]), inner: below(all["inner"]) };
    }
    default:
      throw new DescriptorError("a type is of no kind this client knows");
  }
}

/** Returns the type argument `json` states. */
function argumentOf(json: unknown, depth: number): Argument {
  if (depth > DEPTH) throw new DescriptorError(`a type nests deeper than ${DEPTH} levels`);
  const below = (json: unknown): Argument => argumentOf(json, depth + 1);
  const chosen = (json: unknown): string[] | null =>
    json === null ? null : arrayOf(json, "ctors", (c) => textOf(c, "a constructor's name"));
  const base = baseOf(json);
  if (base !== undefined) return base;
  const kind = kindOf(json);
  switch (kind) {
    case "record":
      return { kind, fields: fieldsOf(only(json, "fields")["fields"], below) };
    case "sum":
      return { kind, ctors: ctorsOf(only(json, "ctors")["ctors"], below) };
    case "set":
      return { kind, element: below(only(json, "element")["element"]) };
    case "key": {
      const all = only(json, "relation", "ctors");
      return { kind, relation: textOf(all["relation"], "a relation"), ctors: chosen(all["ctors"]) };
    }
    case "tag":
      return { kind, of: below(only(json, "of")["of"]) };
    case "declared": {
      const all = only(json, "name", "args", "ctors");
      return {
        kind,
        name: textOf(all["name"], "a name"),
        args: arrayOf(all["args"], "args", below),
        ctors: chosen(all["ctors"]),
      };
    }
    default:
      throw new DescriptorError("a type argument is of no kind this client knows");
  }
}
