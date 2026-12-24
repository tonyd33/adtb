import { type Version, compareBytes, whole, written } from "./bytes.ts";
import type { Client } from "./client.ts";
import { edition } from "./edition.ts";
import type { End } from "./end.ts";
import { DescriptorError, EncodeError, IncompleteError, located } from "./errors.ts";
import type { Binding, CallOptions } from "./messages.ts";
import { type CallReply, type Collector, called } from "./request.ts";
import type { BaseKind, Ctor, Field, SumType, Type } from "./types.ts";
import type {
  CivilDate,
  Codec,
  DateTime,
  Decimal,
  Duration,
  Instant,
  Period,
  Some,
  Time,
  Value,
  ZonedDateTime,
} from "./value.ts";

/** The host type of the values of each base type. */
export interface BaseHosts {
  readonly I8: number;
  readonly I16: number;
  readonly I32: number;
  readonly I64: bigint;
  readonly F32: number;
  readonly F64: number;
  readonly Text: string;
  readonly Bytes: Uint8Array;
  readonly SortKey: Uint8Array;
  readonly Uuid: Uint8Array;
  readonly Instant: Instant;
  readonly Date: CivilDate;
  readonly Time: Time;
  readonly DateTime: DateTime;
  readonly ZonedDateTime: ZonedDateTime;
  readonly Duration: Duration;
  readonly Period: Period;
}

declare const KEY: unique symbol;
declare const NEWTYPE: unique symbol;

/** `V` marked with `Mark`. A `null` cannot be marked. */
type Branded<V, Mark> = V extends null ? null : V & Mark;

/**
 * A value of the key of the relation `R` that names a row of one of the constructors whose ids are
 * `Ctors`.
 */
export type Key<R extends string, Ctors extends bigint, V> = Branded<
  V,
  { readonly [KEY]: { readonly relation: R; readonly ctors: Ctors } }
>;

/** A value of the newtype `N` over `V`. */
export type Newtype<N extends string, V> = Branded<V, { readonly [NEWTYPE]: N }>;

/** A present or absent `T`. */
type Option<T> = null extends T ? Some<T> | null : T | null;

/** The hosts of the fields of `T`, in the order a value's encoding holds them. */
type Fields<T> = { readonly [K in keyof T]: Host<T[K]> };

/** The constructors of a sum by name. */
type Tagged = { readonly $ctor: string };

/** The host type of the part of the sum `T` that the constructors `N` make. */
type Only<T, N extends string> = [T] extends [string]
  ? Extract<T, N>
  : Bare<Extract<T, { readonly $ctor: N }>, N>;

/** `T`, or the names `N` of its constructors when none of them has a field. */
type Bare<T, N> = [T extends unknown ? Exclude<keyof T, "$ctor"> : never] extends [never] ? N : T;

/** Encodes and decodes the values of one type whose host type is `T`. */
export class Host<T> {
  readonly type: Type;
  protected readonly codec: Codec;
  /** Makes a `Host<T>` a host of `T` alone, neither of a wider nor of a narrower type. */
  declare protected readonly exactly: (value: T) => T;

  constructor(type: Type, codec: Codec) {
    this.type = type;
    this.codec = codec;
  }

  /** Returns the encoding of `value`, throwing an EncodeError when it is no value of the type. */
  encode(value: T): Uint8Array {
    return written((w) => this.codec.encode(this.type, value as Value, w));
  }

  /** Returns the value `bytes` hold, throwing a MalformedError when they hold none. */
  decode(bytes: Uint8Array): T {
    return whole(bytes, (r) => this.codec.decode(this.type, r)) as T;
  }
}

/** The host of a type that marks the values of another, whose host type is `V`. */
export class Mark<T, V> extends Host<T> {
  /** Returns `value` as a value of this type. */
  of(value: V): T {
    return value as unknown as T;
  }
}

export class KeyHost<R extends string, Ctors extends bigint, V> extends Mark<Key<R, Ctors, V>, V> {
  /** Returns the host of the keys that name a row of a constructor whose id is one of `ctors`. */
  only<C extends Ctors>(...ctors: readonly C[]): KeyHost<R, C, V> {
    return new KeyHost({ ...this.type, ctors } as Type, this.codec);
  }
}

/** The host of a sum whose values are `T`, `Name` the names of its constructors. */
export class SumHost<T, Name extends string> extends Host<T> {
  /** Returns the host of the values of a constructor `names` lists. */
  only<N extends Name>(...names: readonly N[]): Host<Only<T, N>> {
    const sum = this.type as SumType;
    const ctors = sum.ctors.filter((c) => (names as readonly string[]).includes(c.name));
    return new Host({ ...sum, ctors }, this.codec);
  }
}

/** What a call returned. */
export interface Returned<R> {
  readonly value: R;
  readonly end: End;
}

type Rest<A> = A extends null
  ? [args?: null, options?: CallOptions]
  : [args: A, options?: CallOptions];

/**
 * One callable of a bundle, `A` its arguments by name, null for none, and `R` its result. Call it
 * with a client bound to the bundle.
 *
 * Throws an IncompleteError when the call took effect but not all of its result was sent.
 */
export interface Callable<A, R> {
  (client: Client, ...rest: Rest<A>): Promise<Returned<R>>;
  readonly kind: "query" | "txn" | "fn";
  readonly ordinal: number;
  readonly args: Host<A>;
  readonly result: Host<R>;
  readonly binding: Binding;
}

/** Returns whether `a` and `b` bind one bundle at one version. */
export function bindsAlike(a: Binding, b: Binding): boolean {
  const same = (v: Version | undefined, w: Version | undefined): boolean =>
    v === undefined || w === undefined
      ? v === w
      : v.position === w.position && compareBytes(v.hash, w.hash) === 0;
  return a.bundle === b.bundle && same(a.pins, b.pins) && same(a.catalog, b.catalog);
}

/** Returns the encoding of the arguments `args` of `call`. */
export function argsOf<A, R>(call: Callable<A, R>, args: A): Uint8Array {
  try {
    return call.args.encode(args);
  } catch (e) {
    throw located(e, "the arguments");
  }
}

/** Returns a collector of the reply to `call`. */
export function returned<A, R>(codec: Codec, call: Callable<A, R>): Collector<Returned<R>> {
  const { type } = call.result;
  const rows = called(codec, type);
  const value = async (reply: CallReply): Promise<Returned<R>> => {
    if (reply.end.incomplete) throw new IncompleteError(reply.rows, reply.end);
    return { value: (type.kind === "set" ? reply.rows : reply.rows[0]) as R, end: reply.end };
  };
  return {
    takes: rows.takes,
    take(kind, body) {
      const whole = rows.take(kind, body);
      return whole && { reply: Promise.resolve(whole.reply).then(value) };
    },
  };
}

/** Returns the version at `position` whose hash `digits` spells in hexadecimal. */
export function version(position: bigint, digits: string): Version {
  if (!/^[0-9a-f]{64}$/.test(digits)) throw new EncodeError("a version's hash is no 32 bytes");
  return { position, hash: new Uint8Array(Buffer.from(digits, "hex")) };
}

/** Makes the hosts of the types and calls of one bundle, whose generated code names each. */
export class Wire {
  readonly #binding: Binding;
  readonly #codec: Codec;

  /** Throws a DescriptorError for a binding whose edition this client does not implement. */
  constructor(binding: Binding) {
    const known = edition(binding.edition);
    if (known === undefined) {
      throw new DescriptorError(`this client does not implement the edition ${binding.edition}`);
    }
    this.#binding = binding;
    this.#codec = known.codec;
  }

  base<K extends BaseKind>(kind: K): Host<BaseHosts[K]> {
    return new Host({ kind }, this.#codec);
  }

  decimal(scale: number): Host<Decimal> {
    return new Host({ kind: "Decimal", scale }, this.#codec);
  }

  /** Returns the host of `()`. */
  unit(): Host<null> {
    return new Host({ kind: "record", name: "", fields: [] }, this.#codec);
  }

  /** Returns the host of the prelude's `Bool`, or of its constructor `only`. */
  bool(only?: "False" | "True"): Host<boolean> {
    const { False, True } = this.#codec.prelude;
    const ctors = [
      { tag: False, name: "False", fields: [] },
      { tag: True, name: "True", fields: [] },
    ];
    return this.#prelude("Bool", ctors, only);
  }

  /** Returns the host of the prelude's `Option` of `held`, or of its constructor `Some`. */
  option<T>(held: Host<T>, only?: "Some"): Host<Option<T>> {
    const { None, Some } = this.#codec.prelude;
    const some = { tag: Some, name: "Some", fields: [{ name: "value", type: held.type }] };
    return this.#prelude("Option", [{ tag: None, name: "None", fields: [] }, some], only);
  }

  /** Returns the host of the prelude's `None`. */
  none(): Host<null> {
    const none = { tag: this.#codec.prelude.None, name: "None", fields: [] };
    return this.#prelude("Option", [none], undefined);
  }

  #prelude<T>(name: string, ctors: readonly Ctor[], only: string | undefined): Host<T> {
    const held = only === undefined ? ctors : ctors.filter((c) => c.name === only);
    return new Host({ kind: "sum", name: `prelude::${name}`, ctors: held }, this.#codec);
  }

  set<T>(element: Host<T>): Host<readonly T[]> {
    return new Host({ kind: "set", element: element.type }, this.#codec);
  }

  /** Returns the host of a record, `name` empty for an anonymous one. */
  record<T>(name: string, fields: Fields<T>): Host<T> {
    return new Host({ kind: "record", name, fields: fieldsOf(fields) }, this.#codec);
  }

  /** Returns the host of a sum of nullary constructors alone, each with its tag. */
  literals<T extends string>(name: string, tags: { readonly [N in T]: bigint }): SumHost<T, T> {
    const ctors = Object.entries<bigint>(tags).map(([ctor, tag]) => ({ tag, name: ctor, fields: [] }));
    return new SumHost({ kind: "sum", name, ctors }, this.#codec);
  }

  /** Returns the host of any other sum, each constructor with its tag and its fields. */
  sum<T extends Tagged>(
    name: string,
    all: {
      readonly [N in T["$ctor"]]: readonly [
        tag: bigint,
        fields: Fields<Omit<Extract<T, { readonly $ctor: N }>, "$ctor">>,
      ];
    },
  ): SumHost<T, T["$ctor"]> {
    const ctors = Object.entries<readonly [bigint, Fields<object>]>(all).map(
      ([ctor, [tag, fields]]) => ({ tag, name: ctor, fields: fieldsOf(fields) }),
    );
    return new SumHost({ kind: "sum", name, ctors }, this.#codec);
  }

  /** Returns the host of the key of `relation`, `ctors` the ids of the constructors it may name. */
  key<const R extends string, const Ctors extends bigint, V>(
    relation: R,
    ctors: readonly Ctors[],
    value: Host<V>,
  ): KeyHost<R, Ctors, V> {
    return new KeyHost({ kind: "key", relation, ctors, value: value.type }, this.#codec);
  }

  /** Returns the host of the newtype `name`, whose values `_mark` tells from those of any other type. */
  newtype<const N extends string, V, const M extends string = N>(
    name: N,
    inner: Host<V>,
    _mark?: M,
  ): Mark<Newtype<M, V>, V> {
    return new Mark({ kind: "newtype", name, inner: inner.type }, this.#codec);
  }

  /** Returns the callable `ordinal`, `args` the hosts of its parameters by name, null for none. */
  call<A, R>(
    kind: Callable<A, R>["kind"],
    ordinal: number,
    args: Fields<A>,
    result: Host<R>,
  ): Callable<A, R> {
    const call = async (client: Client, ...rest: Rest<A>): Promise<Returned<R>> => {
      const [held = null, options] = rest as readonly [A?, CallOptions?];
      return client.start(callable, held as A, options).reply;
    };
    const callable = Object.assign(call, {
      kind,
      ordinal,
      args: args === null ? (this.unit() as Host<unknown> as Host<A>) : this.record<A>("", args),
      result,
      binding: this.#binding,
    });
    return callable;
  }
}

function fieldsOf(fields: object): Field[] {
  return Object.entries(fields as Fields<{ readonly [name: string]: unknown }>).map(
    ([name, host]) => ({ name, type: host.type }),
  );
}
