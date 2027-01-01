import { type Position, type Version, type Writer, integer, whole, written } from "./bytes.ts";
import { EncodeError, MalformedError, RefusedError, located } from "./errors.ts";
import { HANDSHAKE_FRAME } from "./frames.ts";
import { type Type, writeType } from "./types.ts";
import type { Codec, Duration, Instant, Value } from "./value.ts";

/** The one protocol version this client speaks. */
export const PROTOCOL = { major: 3, minor: 0 } as const;

/** The least result credit a request grants. */
export const LEAST_CREDIT = 16384;

/** The bundle a connection binds, as its descriptor states it. */
export interface Binding {
  /** `FAMILY-VERSION`. */
  readonly bundle: string;
  readonly pins: Version;
  readonly catalog?: Version;
  readonly edition: string;
}

export interface Hello {
  readonly maxFrame: number;
  readonly clientId: Uint8Array;
  readonly clientName: string;
  readonly database: string;
  readonly binding: Binding | undefined;
  readonly mechanism: string;
  readonly role: string;
  readonly initial: Uint8Array;
  /** The edition an ad hoc session asks for, undefined when bound. */
  readonly edition: string | undefined;
}

export function writeHello(h: Hello): Uint8Array {
  return written((w) => {
    for (let i = 0; i < 2; i++) {
      w.u16(PROTOCOL.major);
      w.u16(PROTOCOL.minor);
    }
    w.list([], () => {});
    w.list([], () => {});
    w.u32(h.maxFrame);
    w.fixed(h.clientId);
    about("clientName", () => w.text(h.clientName));
    about("database", () => w.text(h.database));
    w.option(h.binding, (b) => {
      about("the binding's bundle", () => w.text(b.bundle));
      w.version(b.pins);
      w.option(b.catalog, (v) => w.version(v));
    });
    w.text(h.mechanism);
    about("role", () => w.text(h.role));
    w.bytes(h.initial);
    const { edition } = h;
    w.options(edition === undefined ? [] : [[1, written((v) => v.text(edition))]]);
  });
}

/** What the server states once it accepts a connection. */
export interface Ready {
  readonly maxFrame: number;
  readonly maxStreams: number;
  readonly connection: bigint;
  /** The server's release. */
  readonly server: string;
  readonly edition: string;
  /** The bound bundle's lease expiry, in microseconds since 1970. */
  readonly leaseUntil: bigint | undefined;
  /** The limits below are in microseconds. */
  readonly streamIdle: bigint;
  readonly txnLimit: bigint | undefined;
  readonly idleLimit: bigint | undefined;
}

/** Returns the Ready `body` holds and its SCRAM server-final message. */
export function readReady(body: Uint8Array): { ready: Ready; final: Uint8Array } {
  return whole(body, (r) => {
    const [major, minor] = [r.u16(), r.u16()];
    if (major !== PROTOCOL.major || minor !== PROTOCOL.minor) {
      throw new MalformedError(`the server chose the protocol ${major}.${minor}, not offered`);
    }
    if (r.count() !== 0) throw new MalformedError("the server grants a feature not asked for");
    if (r.text() !== "") throw new MalformedError("the server chose a codec not offered");
    const maxFrame = r.u32();
    if (maxFrame < HANDSHAKE_FRAME) {
      throw new MalformedError(`the server accepts frames of ${maxFrame} bytes`);
    }
    const maxStreams = r.u32();
    const connection = r.u64();
    const server = r.text();
    const edition = r.text();
    const final = r.bytes();
    const ready = {
      maxFrame,
      maxStreams,
      connection,
      server,
      edition,
      leaseUntil: r.option(() => r.i64()),
      streamIdle: r.i64(),
      txnLimit: r.option(() => r.i64()),
      idleLimit: r.option(() => r.i64()),
    };
    r.options([]);
    return { ready, final };
  });
}

/** The reason of each code of an Error before Ready, the first at code 1. */
const REFUSALS = [
  "UnsupportedProtocol",
  "AuthFailed",
  "Overloaded",
  "Malformed",
  "UnknownBundle",
  "VersionMismatch",
  "Retired",
  "BundleExpired",
  "Denied",
  "BundleSuperseded",
  "UnknownDatabase",
  "CatalogMismatch",
  "EditionLocked",
  "UnknownEdition",
  "Shutdown",
  "Serialization",
  "SafePointTimeout",
  "StreamIdle",
  "FileChanged",
  "Fenced",
  "ReplayConflict",
  "Internal",
] as const;

/** Returns the refusal the body of an Error before Ready holds. */
export function readRefusal(body: Uint8Array): RefusedError {
  return whole(body, (r) => {
    const code = r.u16();
    const reason = REFUSALS[code - 1];
    if (reason === undefined) throw new MalformedError(`the refusal code ${code} is unknown`);
    const text = r.text();
    // A server of protocol 1.0 names no version but its own.
    const alone = code === 1 && !text.includes("the client offers");
    const own = `, and this client speaks ${PROTOCOL.major}.${PROTOCOL.minor}: upgrade the server`;
    return new RefusedError(code, reason, text + (alone ? own : ""));
  });
}

export type Durability = "local" | "quorum";

/** What a call and an interactive transaction may both ask for. */
export interface RunOptions {
  readonly deadline?: Instant;
  /** The encoding of the end user's principal, a value of the schema's `Principal`. */
  readonly assert?: Uint8Array;
  readonly durability?: Durability;
  /** Read no snapshot older than this commit. */
  readonly after?: Position;
  readonly limit?: Duration;
  /** From 0 to 255, higher first. */
  readonly priority?: number;
}

export interface TextOptions extends RunOptions {
  /** The interactive transaction to run in. It excludes `assert`, `durability` and `after`. */
  readonly txn?: bigint;
  /** The W3C `traceparent` of the caller's span. */
  readonly trace?: string;
}

export interface CallOptions extends TextOptions {
  /** The most reruns of a registered transaction. `txn` excludes it. */
  readonly retry?: number;
}

export interface BeginOptions extends RunOptions {
  readonly readOnly?: boolean;
  /** With `readOnly`: wait for a safe snapshot. */
  readonly deferrable?: boolean;
}

export interface CommitOptions {
  readonly durability?: Durability;
}

type Option = readonly [number, Uint8Array];

/** Run `write`, whose EncodeError then says it is about `where`. */
function about<T>(where: string, write: () => T): T {
  try {
    return write();
  } catch (e) {
    throw located(e, where);
  }
}

/** Returns the option `key` holding `value` as `write` writes it, or none for undefined. */
function option<T>(
  key: number,
  name: string,
  value: T | undefined,
  write: (w: Writer, value: T) => void,
): Option[] {
  if (value === undefined) return [];
  return [[key, about(`the option ${name}`, () => written((w) => write(w, value)))]];
}

function durable(key: number, durability: Durability | undefined): Option[] {
  return option(key, "durability", durability, (w, d) => {
    if (d !== "local" && d !== "quorum") {
      throw new EncodeError("the durability is neither local nor quorum");
    }
    w.u8(d === "quorum" ? 1 : 0);
  });
}

function callOptions(o: CallOptions, request: bigint | undefined): Option[] {
  const alone = [o.assert, o.durability, o.after, o.retry, request];
  if (o.txn !== undefined && alone.some((x) => x !== undefined)) {
    throw new EncodeError(
      "a call in a transaction takes no assert, durability, after, retry or request number",
    );
  }
  return [
    ...option(1, "txn", o.txn, (w, n) => w.u64(n)),
    ...option(2, "request", request, (w, n) => w.u64(n)),
    ...option(3, "deadline", o.deadline, (w, t) => w.i64(t.micros)),
    ...option(4, "trace", o.trace, (w, t) => w.text(t)),
    ...option(5, "assert", o.assert, (w, p) => w.fixed(p)),
    ...durable(6, o.durability),
    ...option(7, "after", o.after, (w, p) => w.position(p)),
    ...option(8, "limit", o.limit, (w, d) => w.i64(d.micros)),
    ...option(9, "priority", o.priority, (w, n) => w.u8(n)),
    ...option(10, "retry", o.retry, (w, n) => w.uvarint(integer(n, 0, 0xffff_ffff, "a retry"))),
  ];
}

/** Returns the body of a Call of `ordinal` with the concatenated encodings `args`. */
export function writeCall(
  ordinal: number,
  args: Uint8Array,
  credit: number,
  options: CallOptions,
  request?: bigint,
): Uint8Array {
  return written((w) => {
    w.uvarint(integer(ordinal, 0, 0xffff_ffff, "an ordinal"));
    w.u8(0);
    w.u64(BigInt(credit));
    w.bytes(args);
    w.options(callOptions(options, request));
  });
}

/** A parameter of ad hoc text: its type and a value of it. */
export interface Param {
  readonly name: string;
  readonly type: Type;
  readonly value: Value;
}

export function writeText(
  text: string,
  params: readonly Param[],
  codec: Codec,
  credit: number,
  options: TextOptions,
  request?: bigint,
): Uint8Array {
  if (Object.hasOwn(options, "retry")) throw new EncodeError("ad hoc text takes no retry");
  return written((w) => {
    about("the text", () => w.text(text));
    w.u8(0);
    w.u64(BigInt(credit));
    w.options(callOptions(options, request));
    let place = 0;
    w.list(params, (p) => {
      about(`the name of the parameter ${place}`, () => w.text(p.name));
      about(`the type of the parameter ${p.name}`, () => writeType(w, p.type));
      about(`the parameter ${p.name}`, () => codec.encode(p.type, p.value, w));
      place += 1;
    });
  });
}

export function writeBegin(o: BeginOptions): Uint8Array {
  const flag = (set: boolean | undefined): true | undefined => (set === true ? true : undefined);
  return written((w) =>
    w.options([
      ...option(1, "readOnly", flag(o.readOnly), () => {}),
      ...option(2, "deadline", o.deadline, (v, t) => v.i64(t.micros)),
      ...option(3, "assert", o.assert, (v, p) => v.fixed(p)),
      ...durable(4, o.durability),
      ...option(5, "after", o.after, (v, p) => v.position(p)),
      ...option(6, "deferrable", flag(o.deferrable), () => {}),
      ...option(7, "limit", o.limit, (v, d) => v.i64(d.micros)),
      ...option(8, "priority", o.priority, (v, n) => v.u8(n)),
    ]),
  );
}

export function writeCommit(txn: bigint, options: CommitOptions, request?: bigint): Uint8Array {
  return written((w) => {
    about("the transaction", () => w.u64(txn));
    w.options([...option(1, "request", request, (v, n) => v.u64(n)), ...durable(2, options.durability)]);
  });
}

/** Returns the transaction id the body of a TxnOpened holds. */
export function readTxn(body: Uint8Array): bigint {
  const txn = whole(body, (r) => r.i64());
  if (txn <= 0n) throw new MalformedError(`the transaction id ${txn} is not positive`);
  return txn;
}

/** Returns the one field of an AuthChallenge. */
export function readChallenge(body: Uint8Array): Uint8Array {
  return whole(body, (r) => r.bytes());
}

/** Returns the body of an AuthResponse carrying `bytes`. */
export function writeResponse(bytes: Uint8Array): Uint8Array {
  return written((w) => w.bytes(bytes));
}
