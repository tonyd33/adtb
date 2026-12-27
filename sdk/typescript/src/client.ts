import { written } from "./bytes.ts";
import { type Address, Connection } from "./connection.ts";
import { EDITIONS, type Edition, edition } from "./edition.ts";
import {
  AdtbError,
  ConnectError,
  ConnectionError,
  EncodeError,
  MalformedError,
  ServerError,
  UnsettledError,
  UnwrittenError,
} from "./errors.ts";
import { Got, type GotKind, HANDSHAKE_FRAME, MOST_BUFFERED, Sent, type SentKind } from "./frames.ts";
import type { End } from "./end.ts";
import { type Callable, type Returned, argsOf, bindsAlike, returned } from "./host.ts";
import {
  type BeginOptions,
  type Binding,
  type CallOptions,
  type CommitOptions,
  LEAST_CREDIT,
  type Param,
  type Ready,
  type TextOptions,
  readChallenge,
  readReady,
  readRefusal,
  writeBegin,
  writeCall,
  writeCommit,
  writeHello,
  writeResponse,
  writeText,
} from "./messages.ts";
import {
  type CallReply,
  type Collector,
  type Numbers,
  Request,
  type TextReply,
  answered,
  called,
  committed,
  opened,
  rolledBack,
} from "./request.ts";
import { Scram } from "./scram.ts";
import type { Type } from "./types.ts";
import type { Codec, Value } from "./value.ts";

const PREFACE = new Uint8Array([0x61, 0x64, 0x74, 0x00]);
const DEFAULT_CREDIT = 1 << 24;
const LONGEST_WAIT = 0x7fff_ffff;
const NO_CLIENT = "00".repeat(16);

/** How a connection proves its role. */
export type Auth =
  | { readonly mechanism: "peer" | "certificate" }
  | { readonly mechanism: "SCRAM-SHA-256" | "SCRAM-SHA-256-PLUS"; readonly password: string };

export interface ClientOptions {
  readonly address: Address;
  readonly role: string;
  readonly auth: Auth;
  /** The bundle to bind, none for an ad hoc session. */
  readonly binding?: Binding;
  /** The edition an ad hoc session asks for, the newest this client implements by default. */
  readonly edition?: string;
  /** The database served, the listener's default when absent. */
  readonly database?: string;
  /** The 16 bytes of the client instance's id, which a request number needs. */
  readonly clientId?: Uint8Array;
  readonly clientName?: string;
  /** The largest frame body to accept, from 16384 to 2^26, the most a message may hold. */
  readonly maxFrame?: number;
  /**
   * The result credit each request grants first, at least 16384 and by default 16 MiB: the bytes
   * of its result that may be on their way at once. A row larger than it arrives in parts.
   */
  readonly credit?: number;
  /**
   * How long to wait for the server's next byte before ending the connection, 30 s by default. The
   * wait runs from the last byte received or, when nothing waited then, from the first send since.
   */
  readonly timeoutMs?: number;
}

/** A request sent whose reply has not come. */
export interface Pending<T> {
  readonly reply: Promise<T>;
  /** Send Cancel, nothing once the reply has come. */
  cancel(): void;
}

export interface TransactOptions {
  readonly begin?: BeginOptions;
  /** The most transactions to begin. */
  readonly attempts: number;
  /** Numbers for each Commit, so one whose outcome is unknown can be sent again. */
  readonly numbers?: Numbers;
}

/** What an interactive transaction returned. */
export interface Committed<T> {
  readonly value: T;
  readonly end: End;
  /** The transactions it began. */
  readonly attempts: number;
}

function bounded(n: number, low: number, high: number, what: string): number {
  if (!Number.isInteger(n) || n < low || n > high) {
    throw new ConnectError("options", `${what} is no integer from ${low} to ${high}`);
  }
  return n;
}

/** Returns the password `auth` proves, undefined for a mechanism that proves none. */
function secret(auth: Auth): string | undefined {
  switch (auth?.mechanism) {
    case "peer":
    case "certificate":
      return undefined;
    case "SCRAM-SHA-256":
    case "SCRAM-SHA-256-PLUS":
      if (typeof auth.password === "string") return auth.password;
      throw new ConnectError("options", `${auth.mechanism} needs a password`);
    default:
      throw new ConnectError("options", "the mechanism is unknown");
  }
}

/** Returns the edition `o` asks for, refusing one this client has no descriptor of. */
function asked(o: ClientOptions): Edition {
  if (o.binding !== undefined && o.edition !== undefined) {
    throw new ConnectError("options", "a bound connection has the edition of its bundle");
  }
  const name = o.binding?.edition ?? o.edition;
  const found = name === undefined ? EDITIONS.at(-1) : edition(name);
  if (found === undefined) {
    const known = EDITIONS.map((e) => e.name).join(", ");
    throw new ConnectError("edition", `this client implements the editions ${known} alone`);
  }
  return found;
}

/** A connection after Ready. Its requests run at once, each on a stream of its own. */
export class Client {
  readonly ready: Ready;
  /** The edition of the prelude sums and errors the connection receives. */
  readonly edition: Edition;
  readonly #connection: Connection;
  readonly #credit: number;
  readonly #clientId: string;
  /** The bundle bound, undefined on an ad hoc session. */
  readonly #binding: Binding | undefined;

  private constructor(
    connection: Connection,
    ready: Ready,
    known: Edition,
    credit: number,
    clientId: string,
    binding: Binding | undefined,
  ) {
    this.#connection = connection;
    this.ready = ready;
    this.edition = known;
    this.#credit = credit;
    this.#clientId = clientId;
    this.#binding = binding;
  }

  /**
   * Connect and wait for Ready.
   *
   * Throws a ConnectError when no connection is made, a RefusedError when the server refuses the
   * handshake and a MalformedError when it breaks the protocol.
   */
  static async connect(o: ClientOptions): Promise<Client> {
    const known = asked(o);
    const maxFrame = bounded(o.maxFrame ?? 65536, HANDSHAKE_FRAME, MOST_BUFFERED, "maxFrame");
    const credit = bounded(o.credit ?? DEFAULT_CREDIT, LEAST_CREDIT, Number.MAX_SAFE_INTEGER, "credit");
    const timeoutMs = bounded(o.timeoutMs ?? 30_000, 1, LONGEST_WAIT, "timeoutMs");
    const clientId = o.clientId ?? new Uint8Array(16);
    if (clientId.length !== 16) throw new ConnectError("options", "a client id is no 16 bytes");
    const password = secret(o.auth);
    const plus = o.auth.mechanism === "SCRAM-SHA-256-PLUS";
    if (plus && "unix" in o.address) {
      throw new ConnectError("unbindable", "a Unix socket has no channel to bind");
    }
    const connection = await Connection.open(o.address, timeoutMs, {
      accepted: maxFrame,
      scram: password !== undefined,
    });
    try {
      const channel = plus ? connection.endPoint() : undefined;
      if (plus && channel === undefined) {
        const why = "the server's certificate names no hash this client knows";
        throw new ConnectError("unbindable", why);
      }
      const scram = password === undefined ? undefined : new Scram(password, channel);
      const hello = writeHello({
        maxFrame,
        clientId,
        clientName: o.clientName ?? "adtb-typescript",
        database: o.database ?? "",
        binding: o.binding,
        mechanism: o.auth.mechanism,
        role: o.role,
        initial: scram?.first() ?? new Uint8Array(),
        edition: o.binding === undefined ? known.name : undefined,
      });
      connection.send(Sent.Hello, hello, PREFACE);
      const ready = await shaken(connection, scram);
      if (ready.edition !== known.name) {
        throw new ConnectError("edition", `the server serves the edition ${ready.edition}`);
      }
      connection.ready(ready.maxFrame, known);
      const id = Buffer.from(clientId).toString("hex");
      return new Client(connection, ready, known, credit, id, o.binding);
    } catch (e) {
      connection.close();
      const why = e instanceof UnwrittenError && e.cause instanceof AdtbError ? e.cause : e;
      if (why instanceof ConnectionError) {
        throw new ConnectError(why.reason, why.message, { cause: why });
      }
      throw why;
    }
  }

  /** Returns the encoding of `value`, a host value of `type`. */
  encode(type: Type, value: Value): Uint8Array {
    return written((w) => this.edition.codec.encode(type, value, w));
  }

  #start<T>(
    kind: SentKind,
    body: Uint8Array,
    collect: Collector<T>,
    cancelled = false,
  ): Pending<T> {
    let stream = 0;
    const reply = new Promise<T>((resolve, reject) => {
      const handler = {
        takes: (got: GotKind): boolean => got === Got.Error || collect.takes(got),
        message: (got: GotKind, bytes: Uint8Array): boolean => {
          if (got === Got.Error) {
            reject(this.edition.failure(bytes));
            return true;
          }
          const whole = collect.take(got, bytes);
          if (whole === undefined) return false;
          resolve(whole.reply);
          return true;
        },
        fail: reject,
      };
      stream = this.#connection.request(kind, body, handler, cancelled);
    });
    return { reply, cancel: () => this.#connection.cancel(stream) };
  }

  /**
   * Send Call of `ordinal` of the bound bundle, `args` its arguments' encodings concatenated and
   * `result` the type its descriptor gives, with Cancel in the same write when `cancelled`.
   */
  startCall(
    ordinal: number,
    args: Uint8Array,
    result: Type,
    options: CallOptions = {},
    cancelled = false,
  ): Pending<CallReply> {
    const body = writeCall(ordinal, args, this.#credit, options);
    return this.#start(Sent.Call, body, called(this.edition.codec, result), cancelled);
  }

  async call(
    ordinal: number,
    args: Uint8Array,
    result: Type,
    options: CallOptions = {},
  ): Promise<CallReply> {
    return this.startCall(ordinal, args, result, options).reply;
  }

  /** Send `call` with the arguments `args`, with Cancel in the same write when `cancelled`. */
  start<A, R>(
    call: Callable<A, R>,
    args: A,
    options: CallOptions = {},
    cancelled = false,
  ): Pending<Returned<R>> {
    const body = writeCall(call.ordinal, this.#args(call, args), this.#credit, options);
    return this.#start(Sent.Call, body, returned(this.edition.codec, call), cancelled);
  }

  /** Returns the encoding of `args`, refusing a call of a bundle this connection does not bind. */
  #args<A, R>(call: Callable<A, R>, args: A): Uint8Array {
    if (this.#binding === undefined || !bindsAlike(this.#binding, call.binding)) {
      throw new EncodeError(`the connection does not bind ${call.binding.bundle} as the call's code does`);
    }
    return argsOf(call, args);
  }

  /** Send ad hoc `text`, with Cancel in the same write when `cancelled`. */
  startText(
    text: string,
    params: readonly Param[] = [],
    options: TextOptions = {},
    cancelled = false,
  ): Pending<TextReply> {
    const body = writeText(text, params, this.edition.codec, this.#credit, options);
    return this.#start(Sent.CallText, body, answered(this.edition.codec), cancelled);
  }

  async text(
    text: string,
    params: readonly Param[] = [],
    options: TextOptions = {},
  ): Promise<TextReply> {
    return this.startText(text, params, options).reply;
  }

  /** Begin an interactive transaction. Returns its id. */
  async begin(options: BeginOptions = {}): Promise<bigint> {
    return this.#start(Sent.Begin, writeBegin(options), opened).reply;
  }

  async commit(txn: bigint, options: CommitOptions = {}): Promise<End> {
    return this.#start(Sent.Commit, writeCommit(txn, options), committed).reply;
  }

  async rollback(txn: bigint): Promise<End> {
    return this.#start(Sent.Rollback, written((w) => w.u64(txn)), rolledBack).reply;
  }

  /** Returns Call as `call` sends it, under the next of `numbers`. */
  callRequest(
    numbers: Numbers,
    ordinal: number,
    args: Uint8Array,
    result: Type,
    options: CallOptions = {},
  ): Request<CallReply> {
    return this.#numbered(numbers, Sent.Call, (codec) => called(codec, result), (n) =>
      writeCall(ordinal, args, this.#credit, options, n),
    );
  }

  /** Returns `call` of `args` as `start` sends it, under the next of `numbers`. */
  request<A, R>(
    numbers: Numbers,
    call: Callable<A, R>,
    args: A,
    options: CallOptions = {},
  ): Request<Returned<R>> {
    const held = this.#args(call, args);
    return this.#numbered(numbers, Sent.Call, (codec) => returned(codec, call), (n) =>
      writeCall(call.ordinal, held, this.#credit, options, n),
    );
  }

  /** Returns CallText as `text` sends it, under the next of `numbers`. */
  textRequest(
    numbers: Numbers,
    text: string,
    params: readonly Param[] = [],
    options: TextOptions = {},
  ): Request<TextReply> {
    return this.#numbered(numbers, Sent.CallText, answered, (n) =>
      writeText(text, params, this.edition.codec, this.#credit, options, n),
    );
  }

  /** Returns Commit of `txn` under the next of `numbers`. */
  commitRequest(numbers: Numbers, txn: bigint, options: CommitOptions = {}): Request<End> {
    return this.#numbered(numbers, Sent.Commit, () => committed, (n) => writeCommit(txn, options, n));
  }

  #numbered<T>(
    numbers: Numbers,
    kind: SentKind,
    collector: (codec: Codec) => Collector<T>,
    body: (number: bigint) => Uint8Array,
  ): Request<T> {
    if (this.#clientId === NO_CLIENT) throw new EncodeError("a request number needs a client id");
    const number = numbers.draw();
    const sending = { clientId: this.#clientId, kind, body: body(number), collector };
    return new Request(number, sending);
  }

  /**
   * Send `request` and wait for its reply. Send it again, on a new connection of the same client
   * id once this one has ended, while it throws an AdtbError that is `unsettled`.
   */
  async send<T>(request: Request<T>): Promise<T> {
    const { kind, body, collector } = Request.sending(request, this.#clientId);
    return this.#start(kind, body, collector(this.edition.codec)).reply;
  }

  /**
   * Run `f` in a new interactive transaction, given its id, and commit it. Run it again in a fresh
   * transaction while a call of it or its Commit fails with `Retry { Serialization }`, at most
   * `attempts` times in all. Any other failure of `f` rolls the transaction back and is thrown.
   * With `numbers`, a Commit whose outcome is unknown throws an UnsettledError, and after any other
   * failure nothing was committed.
   *
   * Preconditions: `f` has no effect outside the database.
   */
  async transact<T>(
    options: TransactOptions,
    f: (txn: bigint) => Promise<T>,
  ): Promise<Committed<T>> {
    const { begin = {}, numbers, attempts } = options;
    if (!Number.isInteger(attempts) || attempts < 1) {
      throw new EncodeError("the attempts are no positive integer");
    }
    for (let attempt = 1; ; attempt++) {
      const again = (e: unknown): boolean =>
        e instanceof ServerError && e.isSerialization && attempt < attempts;
      const txn = await this.begin(begin);
      let value: T;
      try {
        value = await f(txn);
      } catch (e) {
        if (again(e)) continue;
        await this.#abandoned(txn);
        throw e;
      }
      const request = numbers && this.commitRequest(numbers, txn);
      try {
        const end = await (request ? this.send(request) : this.commit(txn));
        return { value, end, attempts: attempt };
      } catch (e) {
        if (again(e)) continue;
        if (request && e instanceof AdtbError && e.unsettled) throw new UnsettledError(request, e);
        throw e;
      }
    }
  }

  /** Roll `txn` back. One that cannot be is aborted by the server at its time limit. */
  async #abandoned(txn: bigint): Promise<void> {
    try {
      await this.rollback(txn);
    } catch (e) {
      if (!(e instanceof AdtbError)) throw e;
    }
  }

  /** Send Ping and wait for its Pong. */
  async ping(): Promise<void> {
    return this.#connection.ping();
  }

  /** Send Goodbye and wait for the server to close the connection. */
  async goodbye(): Promise<void> {
    return this.#connection.goodbye();
  }

  /** Close the connection without Goodbye, cancelling every call still running on it. */
  close(): void {
    this.#connection.close();
  }
}

/** Answer the server's challenge until it is Ready, checking its proof. */
async function shaken(connection: Connection, scram: Scram | undefined): Promise<Ready> {
  for (;;) {
    const { kind, body } = await connection.next();
    if (kind === Got.Error) throw readRefusal(body);
    if (kind === Got.AuthChallenge) {
      if (scram === undefined) throw new MalformedError("the server challenges what proves nothing");
      const challenge = readChallenge(body);
      connection.send(Sent.AuthResponse, writeResponse(await scram.last(challenge)));
    } else {
      const { ready, final } = readReady(body);
      if (scram !== undefined) scram.verify(final);
      else if (final.length > 0) throw new MalformedError("Ready proves what nothing asked for");
      return ready;
    }
  }
}
