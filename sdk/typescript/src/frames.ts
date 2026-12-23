import { Reader, concat, written } from "./bytes.ts";
import { MalformedError } from "./errors.ts";

/** The messages this client sends. */
export const Sent = {
  Hello: 0x01,
  AuthResponse: 0x02,
  Ping: 0x03,
  Cancel: 0x04,
  Credit: 0x05,
  Goodbye: 0x06,
  Call: 0x10,
  CallText: 0x11,
  Begin: 0x12,
  Commit: 0x13,
  Rollback: 0x14,
} as const;

/** The messages this client accepts. */
export const Got = {
  AuthChallenge: 0x40,
  Ready: 0x41,
  Pong: 0x42,
  Push: 0x43,
  ResultType: 0x50,
  Rows: 0x51,
  End: 0x54,
  Error: 0x55,
  TxnOpened: 0x56,
} as const;

export type SentKind = (typeof Sent)[keyof typeof Sent];
export type GotKind = (typeof Got)[keyof typeof Got];

const KINDS = Object.values(Got);

/** The kinds sent on stream 0 alone. An Error is sent on any stream, every other on a request's. */
const CONTROL: readonly GotKind[] = [Got.AuthChallenge, Got.Ready, Got.Pong, Got.Push];

const HEADER = 12;
const MORE = 1;

/** The largest frame body before Ready, and the least a peer may state it accepts. */
export const HANDSHAKE_FRAME = 16384;
const LARGEST_SENT = 65536;

/** The most bytes the messages of one connection hold before they are whole. */
export const MOST_BUFFERED = 1 << 26;

export interface Frame {
  readonly stream: number;
  readonly kind: GotKind;
  readonly more: boolean;
  readonly body: Uint8Array;
}

export interface Message {
  readonly stream: number;
  readonly kind: GotKind;
  readonly body: Uint8Array;
}

/** Returns the frames of the message `body` of `kind` on `stream`, each within `most` bytes. */
export function framed(
  stream: number,
  kind: SentKind,
  body: Uint8Array,
  most: number,
): Uint8Array {
  const size = Math.min(most, LARGEST_SENT);
  return written((w) => {
    let at = 0;
    do {
      const part = body.subarray(at, at + size);
      at += part.length;
      w.u32(part.length);
      w.u32(stream);
      w.u8(kind);
      w.u8(at < body.length ? MORE : 0);
      w.u16(0);
      w.fixed(part);
    } while (at < body.length);
  });
}

type Header = Omit<Frame, "body"> & { readonly length: number };

/** Returns the header `bytes` hold, refusing a body of more than `most` bytes. */
function header(bytes: Uint8Array, most: number): Header {
  const r = new Reader(bytes);
  const length = r.u32();
  const stream = r.u32();
  const code = r.u8();
  const flags = r.u8();
  if (length > most) throw new MalformedError(`a frame of ${length} bytes exceeds ${most}`);
  if ((flags & ~MORE) !== 0) throw new MalformedError(`a frame has the flags ${flags}`);
  if (r.u16() !== 0) throw new MalformedError("a frame's reserved field is not 0");
  const kind = KINDS.find((k) => k === code);
  if (kind === undefined) {
    throw new MalformedError(`the server sent the kind 0x${code.toString(16)}`);
  }
  if (kind !== Got.Error && CONTROL.includes(kind) !== (stream === 0)) {
    throw new MalformedError(`the server sent the kind 0x${code.toString(16)} on stream ${stream}`);
  }
  return { length, stream, kind, more: (flags & MORE) !== 0 };
}

/** Cuts the server's bytes into frames. */
export class Frames {
  /** The largest frame body it accepts. */
  most = HANDSHAKE_FRAME;
  #chunks: Uint8Array[] = [];
  #held = 0;
  #header: Header | undefined;

  push(chunk: Uint8Array): void {
    this.#chunks.push(chunk);
    this.#held += chunk.length;
  }

  #take(n: number): Uint8Array | undefined {
    if (this.#held < n) return undefined;
    const all = this.#chunks.length === 1 ? (this.#chunks[0] as Uint8Array) : concat(this.#chunks);
    this.#chunks = [all.subarray(n)];
    this.#held -= n;
    return all.subarray(0, n);
  }

  /** Returns the next whole frame, checking its header before its body is awaited. */
  next(): Frame | undefined {
    if (this.#header === undefined) {
      const bytes = this.#take(HEADER);
      if (bytes === undefined) return undefined;
      this.#header = header(bytes, this.most);
    }
    const { length, ...rest } = this.#header;
    const body = this.#take(length);
    if (body === undefined) return undefined;
    this.#header = undefined;
    return { ...rest, body };
  }
}

/** Joins the frames of each stream into messages. */
export class Messages {
  readonly #partial = new Map<number, { kind: GotKind; parts: Uint8Array[]; size: number }>();
  readonly #most: number;
  #held = 0;

  constructor(most = MOST_BUFFERED) {
    this.#most = most;
  }

  /** Returns the message `frame` completes. */
  push(frame: Frame): Message | undefined {
    const { stream, kind, more, body } = frame;
    const begun = this.#partial.get(stream);
    if (begun !== undefined && begun.kind !== kind) {
      throw new MalformedError(`a message on stream ${stream} changes its kind`);
    }
    if (this.#held + body.length > this.#most) {
      throw new MalformedError(`messages of more than ${this.#most} bytes are unfinished`);
    }
    if (more) {
      const into = begun ?? { kind, parts: [], size: 0 };
      if (body.length > 0) into.parts.push(body);
      into.size += body.length;
      this.#held += body.length;
      this.#partial.set(stream, into);
      return undefined;
    }
    if (begun === undefined) return { stream, kind, body };
    this.#partial.delete(stream);
    this.#held -= begun.size;
    return { stream, kind, body: concat([...begun.parts, body]) };
  }
}
