import { type Reader, whole, wide } from "./bytes.ts";
import { EncodeError, MalformedError } from "./errors.ts";
import { Got, type GotKind, type SentKind } from "./frames.ts";
import { type End, endOf } from "./end.ts";
import { readTxn } from "./messages.ts";
import { type Type, readType } from "./types.ts";
import type { Codec, Value } from "./value.ts";

/** Takes the messages of a stream but Error in turn. */
export interface Collector<T> {
  /** Returns whether a message of `kind` may come next. */
  takes(kind: GotKind): boolean;
  /** Takes a message of a kind that may come. Returns the reply once one completes it. */
  take(kind: GotKind, body: Uint8Array): { readonly reply: T | Promise<T> } | undefined;
}

/** The reply to a Call: each element of its result, one for a result that is no set. */
export interface CallReply {
  readonly rows: readonly Value[];
  readonly end: End;
}

/** The result of one item of ad hoc text. */
export interface TextResult {
  /** The type of each row. */
  readonly type: Type;
  /** Whether the rows come in the order of an `order by`. */
  readonly ordered: boolean;
  readonly rows: readonly Value[];
}

export interface TextReply {
  readonly results: readonly TextResult[];
  readonly end: End;
}

function rowsOf(codec: Codec, type: Type, body: Uint8Array): Value[] {
  return whole(body, (r) => r.list(() => codec.decode(type, r)));
}

/**
 * Returns a collector of a Call's reply, `result` the type its signature gives. It refuses a result
 * that is no set and yet no one element, unless the End says that it is incomplete.
 */
export function called(codec: Codec, result: Type): Collector<CallReply> {
  const type = result.kind === "set" ? result.element : result;
  const rows: Value[] = [];
  return {
    takes: (kind) => kind === Got.Rows || kind === Got.End,
    take(kind, body) {
      if (kind === Got.End) {
        const end = endOf(body, rows.length);
        if (result.kind !== "set" && rows.length !== 1 && !end.incomplete) {
          throw new MalformedError(`a result that is no set has ${rows.length} elements`);
        }
        return { reply: { rows, end } };
      }
      for (const row of rowsOf(codec, type, body)) rows.push(row);
      return undefined;
    },
  };
}

function flag(r: Reader): boolean {
  const n = r.u8();
  if (n > 1) throw new MalformedError(`a result has the ordered flag ${n}`);
  return n === 1;
}

/** Returns a collector of a CallText's reply. */
export function answered(codec: Codec): Collector<TextReply> {
  const results: { type: Type; ordered: boolean; rows: Value[] }[] = [];
  return {
    takes: (kind) =>
      kind === Got.ResultType || kind === Got.End || (kind === Got.Rows && results.length > 0),
    take(kind, body) {
      const last = results.at(-1);
      if (kind === Got.End) {
        const rows = results.reduce((n, r) => n + r.rows.length, 0);
        return { reply: { results, end: endOf(body, rows) } };
      }
      if (kind === Got.Rows && last !== undefined) {
        for (const row of rowsOf(codec, last.type, body)) last.rows.push(row);
      } else {
        const [type, ordered] = whole(body, (r) => [readType(r), flag(r)] as const);
        results.push({ type, ordered, rows: [] });
      }
      return undefined;
    },
  };
}

/** Collects the transaction id that answers a Begin. */
export const opened: Collector<bigint> = {
  takes: (kind) => kind === Got.TxnOpened,
  take: (_, body) => ({ reply: readTxn(body) }),
};

/** Collects the End that answers a Rollback. */
export const rolledBack: Collector<End> = {
  takes: (kind) => kind === Got.End,
  take: (_, body) => ({ reply: endOf(body, 0) }),
};

/** Collects the End that answers a Commit, which carries its position. */
export const committed: Collector<End> = {
  takes: rolledBack.takes,
  take(_, body) {
    const end = endOf(body, 0);
    if (end.commit === undefined) {
      throw new MalformedError("the End of a Commit carries no commit position");
    }
    return { reply: end };
  },
};

/** The request numbers of one client id, each drawn once. */
export class Numbers {
  #last: bigint;

  /**
   * Draws the numbers above `last`.
   *
   * Preconditions: `last` is at least every number sent before with the client id.
   */
  constructor(last: bigint) {
    this.#last = wide(last, 64, false, "the last request number");
  }

  draw(): bigint {
    if (this.#last === (1n << 64n) - 1n) {
      throw new EncodeError("every request number is drawn");
    }
    this.#last += 1n;
    return this.#last;
  }
}

/** What a client sends of a request, which nothing else may read or change. */
export interface Sending<T> {
  readonly clientId: string;
  readonly kind: SentKind;
  readonly body: Uint8Array;
  readonly collector: (codec: Codec) => Collector<T>;
}

/**
 * A write carrying a request number: a Call or CallText outside an interactive transaction, or a
 * Commit. Every send of it carries the same number and body.
 */
export class Request<T> {
  readonly number: bigint;
  readonly #sending: Sending<T>;

  constructor(number: bigint, sending: Sending<T>) {
    this.number = number;
    this.#sending = sending;
  }

  /** Returns what a client whose id is `clientId` sends, refusing one of another id. */
  static sending<T>(request: Request<T>, clientId: string): Sending<T> {
    if (request.#sending.clientId !== clientId) {
      throw new EncodeError("a request is sent again under the client id that made it");
    }
    return request.#sending;
  }
}
