import { EncodeError, MalformedError } from "./errors.ts";

const UTF8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
const TO_UTF8 = new TextEncoder();

const U64 = 1n << 64n;

/** A commit position and the history of the database it is on. */
export interface Position {
  readonly epoch: bigint;
  readonly lsn: bigint;
  readonly history: bigint;
}

/** A schema or catalog version: its log position and the 32 bytes of its content hash. */
export interface Version {
  readonly position: bigint;
  readonly hash: Uint8Array;
}

/** Returns the order of `a` and `b` as byte strings: negative, zero or positive. */
export function compareBytes(a: Uint8Array, b: Uint8Array): number {
  const n = Math.min(a.length, b.length);
  for (let i = 0; i < n; i++) {
    const d = (a[i] as number) - (b[i] as number);
    if (d !== 0) return d;
  }
  return a.length - b.length;
}

export function concat(parts: readonly Uint8Array[]): Uint8Array {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let at = 0;
  for (const p of parts) {
    out.set(p, at);
    at += p.length;
  }
  return out;
}

/** Returns the text the UTF-8 `bytes` spell, whether or not it is in NFC. */
export function utf8(bytes: Uint8Array): string {
  try {
    return UTF8.decode(bytes);
  } catch {
    throw new MalformedError("text is not UTF-8");
  }
}

/** Reads the protocol's primitives, throwing a MalformedError where the bytes hold none. */
export class Reader {
  readonly #bytes: Uint8Array;
  readonly #view: DataView;
  #at = 0;

  constructor(bytes: Uint8Array) {
    this.#bytes = bytes;
    this.#view = new DataView(bytes.buffer, bytes.byteOffset, bytes.length);
  }

  get at(): number {
    return this.#at;
  }

  get remaining(): number {
    return this.#bytes.length - this.#at;
  }

  /** Returns the bytes read from `start` on, a view of the input. */
  since(start: number): Uint8Array {
    return this.#bytes.subarray(start, this.#at);
  }

  finish(): void {
    if (this.remaining !== 0) throw new MalformedError(`${this.remaining} bytes are left over`);
  }

  #skip(n: number): number {
    if (n > this.remaining) {
      throw new MalformedError(`${n} bytes are due and ${this.remaining} are left`);
    }
    const at = this.#at;
    this.#at += n;
    return at;
  }

  /** Returns the next `n` bytes, a copy. */
  fixed(n: number): Uint8Array {
    const at = this.#skip(n);
    return new Uint8Array(this.#bytes.subarray(at, at + n));
  }

  u8(): number {
    return this.#view.getUint8(this.#skip(1));
  }
  u16(): number {
    return this.#view.getUint16(this.#skip(2), true);
  }
  u32(): number {
    return this.#view.getUint32(this.#skip(4), true);
  }
  u64(): bigint {
    return this.#view.getBigUint64(this.#skip(8), true);
  }
  i8(): number {
    return this.#view.getInt8(this.#skip(1));
  }
  i16(): number {
    return this.#view.getInt16(this.#skip(2), true);
  }
  i32(): number {
    return this.#view.getInt32(this.#skip(4), true);
  }
  i64(): bigint {
    return this.#view.getBigInt64(this.#skip(8), true);
  }
  i128(): bigint {
    const low = this.u64();
    return (this.i64() << 64n) | low;
  }

  uvarint(): bigint {
    let value = 0n;
    for (let i = 0; i < 10; i++) {
      const byte = this.u8();
      if (i === 9 && byte > 1) throw new MalformedError("a uvarint exceeds 64 bits");
      value |= BigInt(byte & 127) << BigInt(7 * i);
      if (byte < 128) {
        if (i > 0 && byte === 0) throw new MalformedError("a uvarint is not in its shortest form");
        return value;
      }
    }
    throw new MalformedError("a uvarint is longer than 10 bytes");
  }

  /**
   * Returns the count of a list. An element of no bytes is the one value of its type, so more
   * elements than bytes left are refused, one aside.
   */
  count(): number {
    const n = this.uvarint();
    if (n > BigInt(Math.max(this.remaining, 1))) {
      throw new MalformedError(`a list counts ${n} elements in ${this.remaining} bytes`);
    }
    return Number(n);
  }

  bytes(): Uint8Array {
    const n = this.uvarint();
    if (n > BigInt(this.remaining)) {
      throw new MalformedError(`${n} bytes are due and ${this.remaining} are left`);
    }
    return this.fixed(Number(n));
  }

  text(): string {
    const text = utf8(this.bytes());
    if (text.normalize("NFC") !== text) throw new MalformedError("text is not in NFC");
    return text;
  }

  option<T>(read: () => T): T | undefined {
    const tag = this.u8();
    if (tag > 1) throw new MalformedError(`an option has the tag ${tag}`);
    return tag === 0 ? undefined : read();
  }

  list<T>(read: () => T): T[] {
    const n = this.count();
    const out: T[] = [];
    for (let i = 0; i < n; i++) out.push(read());
    return out;
  }

  /** Returns the value of each option of an option list by key, refusing a key not in `known`. */
  options(known: readonly bigint[]): Map<bigint, Uint8Array> {
    const out = new Map<bigint, Uint8Array>();
    let last = -1n;
    this.list(() => {
      const key = this.uvarint();
      if (key <= last) throw new MalformedError(`option ${key} follows option ${last}`);
      if (!known.includes(key)) throw new MalformedError(`option ${key} is unknown`);
      last = key;
      out.set(key, this.bytes());
    });
    return out;
  }

  position(): Position {
    const epoch = this.u64();
    const lsn = this.u64();
    const history = this.u64();
    if ([epoch, lsn, history].some((n) => n >= U64 / 2n)) {
      throw new MalformedError(`the position ${epoch}/${lsn}@${history} is out of range`);
    }
    return { epoch, lsn, history };
  }
}

/** Returns `n`, refusing one that is no integer from `low` to `high`. */
export function integer(n: unknown, low: number, high: number, what: string): number {
  if (typeof n !== "number" || !Number.isInteger(n) || n < low || n > high) {
    throw new EncodeError(`${what} is no integer from ${low} to ${high}`);
  }
  return n;
}

/** Returns `n`, refusing one that is no bigint of `bits` bits. */
export function wide(n: unknown, bits: number, signed: boolean, what: string): bigint {
  const held = typeof n === "bigint" && (signed ? BigInt.asIntN(bits, n) : BigInt.asUintN(bits, n));
  if (held !== n || typeof held !== "bigint") {
    throw new EncodeError(`${what} is no bigint of ${bits} bits`);
  }
  return held;
}

/** Returns why `text` is no Unicode text in NFC and where it stops being one, if it is none. */
function unwritable(text: unknown): string | undefined {
  if (typeof text !== "string") return "a text is no string";
  const half = text.search(/\p{Surrogate}/u);
  if (half >= 0) return `a text holds half a surrogate pair at offset ${half}`;
  const nfc = text.normalize("NFC");
  if (nfc === text) return undefined;
  let at = 0;
  while (text[at] === nfc[at]) at += 1;
  return `a text is not in NFC at offset ${at}`;
}

/** Writes the protocol's primitives, throwing an EncodeError for a value that is none. */
export class Writer {
  #bytes = new Uint8Array(64);
  #view = new DataView(this.#bytes.buffer);
  #length = 0;

  get length(): number {
    return this.#length;
  }

  /** Returns the bytes written, a view that later writes leave as it is. */
  view(): Uint8Array {
    return this.#bytes.subarray(0, this.#length);
  }

  /** Returns the bytes written, a copy. */
  done(): Uint8Array {
    return this.#bytes.slice(0, this.#length);
  }

  #room(n: number): number {
    const at = this.#length;
    if (at + n > this.#bytes.length) {
      const grown = new Uint8Array(Math.max(at + n, 2 * this.#bytes.length));
      grown.set(this.#bytes);
      this.#bytes = grown;
      this.#view = new DataView(grown.buffer);
    }
    this.#length = at + n;
    return at;
  }

  /** Write `n` bytes with `set`, given the view that holds them, which making room replaces. */
  #put(n: number, set: (view: DataView, at: number) => void): void {
    const at = this.#room(n);
    set(this.#view, at);
  }

  fixed(bytes: Uint8Array): void {
    if (!(bytes instanceof Uint8Array)) throw new EncodeError("the bytes are no Uint8Array");
    const at = this.#room(bytes.length);
    this.#bytes.set(bytes, at);
  }

  u8(n: number): void {
    integer(n, 0, 0xff, "a u8");
    this.#put(1, (view, at) => view.setUint8(at, n));
  }
  u16(n: number): void {
    integer(n, 0, 0xffff, "a u16");
    this.#put(2, (view, at) => view.setUint16(at, n, true));
  }
  u32(n: number): void {
    integer(n, 0, 0xffff_ffff, "a u32");
    this.#put(4, (view, at) => view.setUint32(at, n, true));
  }
  u64(n: bigint): void {
    wide(n, 64, false, "a u64");
    this.#put(8, (view, at) => view.setBigUint64(at, n, true));
  }
  i8(n: number): void {
    integer(n, -0x80, 0x7f, "an I8");
    this.#put(1, (view, at) => view.setInt8(at, n));
  }
  i16(n: number): void {
    integer(n, -0x8000, 0x7fff, "an I16");
    this.#put(2, (view, at) => view.setInt16(at, n, true));
  }
  i32(n: number): void {
    integer(n, -0x8000_0000, 0x7fff_ffff, "an I32");
    this.#put(4, (view, at) => view.setInt32(at, n, true));
  }
  i64(n: bigint): void {
    wide(n, 64, true, "an I64");
    this.#put(8, (view, at) => view.setBigInt64(at, n, true));
  }
  i128(n: bigint): void {
    wide(n, 128, true, "an unscaled value");
    this.u64(BigInt.asUintN(64, n));
    this.i64(n >> 64n);
  }

  uvarint(n: bigint | number): void {
    let left = wide(Number.isSafeInteger(n) ? BigInt(n) : n, 64, false, "a uvarint");
    while (left >= 128n) {
      this.u8(Number(left & 127n) | 128);
      left >>= 7n;
    }
    this.u8(Number(left));
  }

  bytes(bytes: Uint8Array): void {
    this.uvarint(bytes.length);
    this.fixed(bytes);
  }

  text(text: string): void {
    const why = unwritable(text);
    if (why !== undefined) throw new EncodeError(why);
    this.bytes(TO_UTF8.encode(text));
  }

  option<T>(value: T | undefined, write: (value: T) => void): void {
    this.u8(value === undefined ? 0 : 1);
    if (value !== undefined) write(value);
  }

  list<T>(values: readonly T[], write: (value: T) => void): void {
    this.uvarint(values.length);
    for (const v of values) write(v);
  }

  /** Append the option list of `options`, each a key and its value's bytes, by increasing key. */
  options(options: readonly (readonly [number, Uint8Array])[]): void {
    this.list(options, ([key, value]) => {
      this.uvarint(key);
      this.bytes(value);
    });
  }

  position(p: Position): void {
    this.u64(p.epoch);
    this.u64(p.lsn);
    this.u64(p.history);
  }

  version(v: Version): void {
    if (v.hash.length !== 32) throw new EncodeError("a version's hash is no 32 bytes");
    this.u64(v.position);
    this.fixed(v.hash);
  }
}

/** Returns the bytes `write` writes. */
export function written(write: (w: Writer) => void): Uint8Array {
  const w = new Writer();
  write(w);
  return w.done();
}

/** Returns what `read` reads of the whole of `bytes`, refusing bytes it leaves. */
export function whole<T>(bytes: Uint8Array, read: (r: Reader) => T): T {
  const r = new Reader(bytes);
  const value = read(r);
  r.finish();
  return value;
}
