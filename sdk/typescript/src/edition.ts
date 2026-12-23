import { readFileSync, readdirSync } from "node:fs";

import { type Reader, whole } from "./bytes.ts";
import { DescriptorError, type ErrorClass, MalformedError, ServerError } from "./errors.ts";
import { type SumType, type Type, decimalOf, keyed, textOf, typeOfJson } from "./types.ts";
import { Codec, prelude } from "./value.ts";

/** The descriptor format versions this client accepts. */
export const FORMATS: readonly number[] = [2];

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
    let json: unknown;
    try {
      json = JSON.parse(text);
    } catch (cause) {
      throw new DescriptorError(`a descriptor is no JSON: ${String(cause)}`);
    }
    const version = typeof json === "object" && json !== null && "version" in json && json.version;
    if (typeof version !== "number" || !FORMATS.includes(version)) {
      throw new DescriptorError(
        `descriptor version ${String(version)} is not one of ${FORMATS.join(", ")}`,
      );
    }
    const top = keyed(json, ["format", "version", "edition", "prelude", "bundle"], "a descriptor");
    if (top["format"] !== "adtb-descriptor") {
      throw new DescriptorError(`the format ${String(top["format"])} is not adtb-descriptor`);
    }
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
    for (const name of ["Serialization", "Shutdown"]) {
      if (!this.#reasons.get("Retry")?.ctors.some((c) => c.name === name)) {
        throw new DescriptorError(`the edition's Retry has no reason ${name}`);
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

function reasons(error: SumType, cls: ErrorClass): SumType {
  const fields = error.ctors.find((c) => c.name === cls)?.fields;
  const [reason] = fields ?? [];
  if (fields?.length !== 1 || reason?.name !== "reason" || reason.type.kind !== "sum") {
    throw new DescriptorError(`the prelude's Error has no ${cls} { reason }`);
  }
  return reason.type;
}

const DIRECTORY = new URL("../editions/", import.meta.url);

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
