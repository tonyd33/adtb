import { readFileSync, readdirSync } from "node:fs";

import { type Reader, type Version, whole } from "./bytes.ts";
import { DescriptorError, type ErrorClass, MalformedError, ServerError } from "./errors.ts";
import {
  type Field,
  type Json,
  type SumType,
  type Type,
  arrayOf,
  decimalOf,
  keyed,
  kindOf,
  textOf,
  typeOfJson,
} from "./types.ts";
import { Codec, type Prelude, prelude } from "./value.ts";

/** The descriptor format versions this client accepts. */
export const FORMATS: readonly number[] = [3];

const CLASSES: readonly ErrorClass[] = ["Retry", "Rejected", "Fatal"];

/** The prelude of one edition: how its values are read and what its errors mean. */
export class Edition {
  readonly name: string;
  readonly codec: Codec;
  /** The type of the prelude's default `Principal`. */
  readonly principal: Type;
  readonly #error: SumType;
  readonly #reasons: ReadonlyMap<ErrorClass, SumType>;
  readonly #notice: SumType;

  /** Reads the descriptor of an edition alone, throwing a DescriptorError for any other text. */
  constructor(text: string) {
    const top = descriptor(text);
    if (top["bundle"] !== null) throw new DescriptorError("an edition's descriptor has a bundle");
    this.name = textOf(top["edition"], "edition");
    const all = keyed(top["prelude"], ["error", "notice", "principal", "bool", "option"], "prelude");
    const ids = {
      bool: keyed(all["bool"], ["False", "True"], "bool"),
      option: keyed(all["option"], ["None", "Some"], "option"),
    };
    this.codec = new Codec(prelude((sum, ctor) => decimalOf(ids[sum][ctor], ctor)));
    this.principal = typeOfJson(all["principal"]);
    const error = typeOfJson(all["error"]);
    if (error.kind !== "sum") throw new DescriptorError("the prelude's Error is no sum");
    this.#error = error;
    const notice = typeOfJson(all["notice"]);
    if (notice.kind !== "sum") throw new DescriptorError("the prelude's Notice is no sum");
    this.#notice = notice;
    this.#reasons = new Map(CLASSES.map((c) => [c, reasons(error, c)]));
    if (error.ctors.length !== CLASSES.length) {
      throw new DescriptorError("the prelude's Error has a class this client does not know");
    }
    for (const [cls, name] of [["Retry", "Serialization"], ["Fatal", "Storage"]] as const) {
      if (!this.#reasons.get(cls)?.ctors.some((c) => c.name === name)) {
        throw new DescriptorError(`the edition's ${cls} has no reason ${name}`);
      }
    }
  }

  /** Returns the error the body of an Error after Ready holds. */
  failure(body: Uint8Array): ServerError {
    const value = whole(body, (r) => r.bytes());
    return whole(value, (r) => {
      const [cls, reason] = this.#class(r);
      const { ctor, fields } = this.codec.variant(reason, r);
      return new ServerError(cls, ctor, fields, value);
    });
  }

  /** Checks that the body of a Push holds one of the edition's notices. */
  notice(body: Uint8Array): void {
    const value = whole(body, (r) => r.bytes());
    whole(value, (r) => this.codec.variant(this.#notice, r));
  }

  #class(r: Reader): [ErrorClass, SumType] {
    const tag = r.uvarint();
    const name = this.#error.ctors.find((c) => c.tag === tag)?.name;
    const cls = CLASSES.find((c) => c === name);
    const reason = cls && this.#reasons.get(cls);
    if (cls === undefined || reason === undefined) {
      throw new MalformedError(`the edition's Error has no class ${tag}`);
    }
    return [cls, reason];
  }
}

/** Returns the members of the descriptor `text`, refusing one of a version not in `FORMATS`. */
function descriptor(text: string): Json {
  let json: unknown;
  try {
    json = JSON.parse(text);
  } catch {
    throw new DescriptorError("a descriptor is no JSON");
  }
  const version = typeof json === "object" && json !== null && "version" in json && json.version;
  if (typeof version !== "number" || !FORMATS.includes(version)) {
    throw new DescriptorError(`the descriptor's version is not one of ${FORMATS.join(", ")}`);
  }
  const top = keyed(json, ["format", "version", "edition", "prelude", "bundle"], "a descriptor");
  if (top["format"] !== "adtb-descriptor") {
    throw new DescriptorError("the format is not adtb-descriptor");
  }
  return top;
}

/** One callable of a bundle. */
export interface BundleCall {
  readonly ordinal: number;
  readonly name: string;
  readonly kind: "query" | "txn" | "fn";
  readonly params: readonly Field[];
  readonly result: Type;
}

/** What the descriptor of a bundle states of it. */
export interface Bundle {
  readonly name: string;
  readonly edition: string;
  readonly pins: Version;
  readonly catalog: Version | undefined;
  readonly calls: readonly BundleCall[];
}

/** Returns the bundle the descriptor `text` states, throwing a DescriptorError for any other text. */
export function readBundle(text: string): Bundle {
  const top = descriptor(text);
  // An edition's descriptor differs from a bundle's by its member `bundle` alone.
  const stated = new Edition(JSON.stringify({ ...top, bundle: null }));
  const known = edition(stated.name);
  if (known !== undefined && !sameIds(known.codec.prelude, stated.codec.prelude)) {
    throw new DescriptorError(`the constructor ids of Bool or Option are not those of ${known.name}`);
  }
  const all = keyed(top["bundle"], ["name", "pins", "catalog", "calls"], "bundle");
  const calls = arrayOf(all["calls"], "calls", callOf);
  if (calls.some((c, i) => c.ordinal <= (calls[i - 1]?.ordinal ?? 0))) {
    throw new DescriptorError("the calls are not in ordinal order");
  }
  const name = textOf(all["name"], "name");
  if (!/^[a-z][a-z0-9_-]*-[0-9][0-9.]*$/.test(name)) {
    throw new DescriptorError(`the bundle's name ${JSON.stringify(name)} is no FAMILY-VERSION`);
  }
  return {
    name,
    edition: textOf(top["edition"], "edition"),
    pins: versionOf(all["pins"], "pins"),
    catalog: all["catalog"] === null ? undefined : versionOf(all["catalog"], "catalog"),
    calls,
  };
}

function sameIds(a: Prelude, b: Prelude): boolean {
  return a.False === b.False && a.True === b.True && a.None === b.None && a.Some === b.Some;
}

function versionOf(json: unknown, what: string): Version {
  const { position, hash } = keyed(json, ["position", "hash"], what);
  const digits = textOf(hash, `the hash of ${what}`);
  if (!/^[0-9a-f]{64}$/.test(digits)) {
    throw new DescriptorError(`the hash of ${what} is no 64 hexadecimal digits`);
  }
  return {
    position: decimalOf(position, `the position of ${what}`),
    hash: new Uint8Array(Buffer.from(digits, "hex")),
  };
}

function callOf(json: unknown): BundleCall {
  const call = keyed(json, ["ordinal", "name", "kind", "params", "result"], "a call");
  const { ordinal, kind } = call;
  if (typeof ordinal !== "number" || !Number.isInteger(ordinal) || ordinal < 1) {
    throw new DescriptorError("an ordinal is no positive integer");
  }
  if (kind !== "query" && kind !== "txn" && kind !== "fn") {
    throw new DescriptorError("a call is of no kind this client knows");
  }
  const params = arrayOf(call["params"], "params", (json) => {
    const param = keyed(json, ["name", "type"], "a parameter");
    return { name: textOf(param["name"], "a name"), type: typeOfJson(param["type"]) };
  });
  // The set a result is counts no level, as its elements alone have a type on the wire.
  const result = typeOfJson(call["result"], kindOf(call["result"]) === "set" ? 0 : 1);
  return { ordinal, name: textOf(call["name"], "name"), kind, params, result };
}

function reasons(error: SumType, cls: ErrorClass): SumType {
  const fields = error.ctors.find((c) => c.name === cls)?.fields;
  const [reason] = fields ?? [];
  if (fields?.length !== 1 || reason?.name !== "reason" || reason.type.kind !== "sum") {
    throw new DescriptorError(`the prelude's Error has no ${cls} { reason }`);
  }
  return reason.type;
}

const DIRECTORY = new URL("../../editions/", import.meta.url);

/** The editions this client implements, oldest first. */
export const EDITIONS: readonly Edition[] = readdirSync(DIRECTORY)
  .sort()
  .map((file) => {
    const edition = new Edition(readFileSync(new URL(file, DIRECTORY), "utf8"));
    if (file !== `${edition.name}.json`) {
      throw new DescriptorError(`${file} describes the edition ${edition.name}`);
    }
    return edition;
  });

/** Returns the edition named `name` if this client implements it. */
export function edition(name: string): Edition | undefined {
  return EDITIONS.find((e) => e.name === name);
}
