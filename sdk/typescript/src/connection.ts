import { randomBytes } from "node:crypto";
import { type Socket, connect as connectPlain, isIP } from "node:net";
import { type TLSSocket, checkServerIdentity, connect as connectTls } from "node:tls";

import { whole, written } from "./bytes.ts";
import { endPoint } from "./cert.ts";
import {
  AdtbError,
  ConnectError,
  ConnectionError,
  MalformedError,
  UnwrittenError,
  codeOf,
} from "./errors.ts";
import {
  Frames,
  Got,
  type GotKind,
  HANDSHAKE_FRAME,
  type Message,
  Messages,
  Sent,
  type SentKind,
  framed,
} from "./frames.ts";

const ALPN = "adt";
const LAST_STREAM = 0xffff_ffff;

export interface TlsOptions {
  /** The PEM certificates of the authorities trusted to issue the server's certificate. */
  readonly ca: string;
  /** The DNS name or IP address the server's certificate is for, the host by default. */
  readonly name?: string;
  /** The PEM certificate chain and key the `certificate` mechanism presents. */
  readonly identity?: { readonly cert: string; readonly key: string };
}

export type Address =
  | { readonly unix: string }
  | { readonly host: string; readonly port: number; readonly tls: TlsOptions };

/** What waits for the messages of one stream. */
export interface Handler {
  /** Returns whether a frame of a message of `kind` may come next. */
  takes(kind: GotKind): boolean;
  /** Takes the stream's next message. Returns whether it is the last. */
  message(kind: GotKind, body: Uint8Array): boolean;
  fail(error: AdtbError): void;
}

/** What a connection's Hello states of what the server may answer. */
export interface Hello {
  /** The largest frame body from Ready on. */
  readonly accepted: number;
  /** Whether it begins a SCRAM exchange, which one challenge answers. */
  readonly scram: boolean;
}

/** Reads what the server sends on stream 0 once it is Ready, throwing for a malformed body. */
export interface Control {
  /** Returns the error the body of an Error holds. */
  failure(body: Uint8Array): AdtbError;
  /** Checks the body of a Push, which the connection drops. */
  notice(body: Uint8Array): void;
}

interface Waiter<T> {
  readonly resolve: (value: T) => void;
  readonly reject: (error: AdtbError) => void;
}

function tlsSocket(host: string, port: number, tls: TlsOptions): TLSSocket {
  // Node trusts its own authorities when it is given none.
  if (typeof tls.ca !== "string" || !tls.ca.includes("-----BEGIN CERTIFICATE-----")) {
    throw new ConnectError("options", "the authorities hold no PEM certificate");
  }
  const name = tls.name ?? host;
  return connectTls({
    host,
    port,
    ca: tls.ca,
    ...(isIP(name) === 0 ? { servername: name } : {}),
    ...(tls.identity ?? {}),
    minVersion: "TLSv1.3",
    ALPNProtocols: [ALPN],
    rejectUnauthorized: true,
    checkServerIdentity: (_, cert) => checkServerIdentity(name, cert),
  });
}

/** Returns a socket connected to `address`, its TLS handshake complete within `timeoutMs`. */
function dialled(address: Address, timeoutMs: number): Promise<Socket> {
  if (typeof address !== "object" || address === null) {
    throw new ConnectError("options", "the address is no object");
  }
  if (!("unix" in address) && address.tls === undefined) {
    throw new ConnectError("plaintext", "a TCP connection needs TLS");
  }
  return new Promise((resolve, reject) => {
    const secure = !("unix" in address);
    let socket: Socket;
    try {
      socket = secure
        ? tlsSocket(address.host, address.port, address.tls)
        : connectPlain({ path: address.unix });
    } catch (e) {
      if (e instanceof AdtbError) throw e;
      throw new ConnectError("options", `the address or its TLS is refused: ${codeOf(e)}`);
    }
    const failed = (e: ConnectError): void => {
      clearTimeout(timer);
      socket.destroy();
      reject(e);
    };
    const timer = setTimeout(
      () => failed(new ConnectError("timeout", `no connection within ${timeoutMs} ms`)),
      timeoutMs,
    );
    socket.on("error", (e) => {
      failed(new ConnectError("transport", `the connection fails: ${codeOf(e)}`));
    });
    socket.on("close", () => failed(new ConnectError("closed", "the server closed the connection")));
    socket.once(secure ? "secureConnect" : "connect", () => {
      if (secure && (socket as TLSSocket).alpnProtocol !== ALPN) {
        failed(new ConnectError("transport", `the server does not serve the protocol ${ALPN}`));
        return;
      }
      clearTimeout(timer);
      resolve(socket);
    });
  });
}

/** One connection: the messages of its streams, and the credit and waits that go with them. */
export class Connection {
  readonly #socket: Socket;
  readonly #timeoutMs: number;
  readonly #frames = new Frames();
  readonly #messages = new Messages();
  readonly #streams = new Map<number, Handler>();
  readonly #pings: (Waiter<void> & { readonly nonce: bigint })[] = [];
  /** The messages of the handshake not yet taken, and what waits for the next. */
  #handshake: Message[] = [];
  /** What came last of the handshake: the challenge waits for the client, the rest for the server. */
  #phase: "greeted" | "challenged" | "answered" | "open" = "greeted";
  #taker: Waiter<Message> | undefined;
  /** Reads the server's own messages on stream 0, set once it is Ready. */
  #control: Control | undefined;
  #goodbye: Waiter<void> | undefined;
  #largestSent = HANDSHAKE_FRAME;
  readonly #hello: Hello;
  #last = 0;
  #timer: ReturnType<typeof setTimeout> | undefined;
  #ended: AdtbError | undefined;

  private constructor(socket: Socket, timeoutMs: number, hello: Hello) {
    this.#socket = socket;
    this.#hello = hello;
    this.#timeoutMs = timeoutMs;
    const closed = (): void => {
      this.#end(new ConnectionError("closed", "the server closed the connection"));
    };
    socket.on("data", (chunk) => this.#data(chunk));
    socket.on("error", (e) => {
      this.#end(new ConnectionError("transport", `the connection fails: ${codeOf(e)}`));
    });
    socket.on("end", closed);
    socket.on("close", closed);
  }

  /**
   * Connect to `address`, whose answers to `hello` are taken, and send nothing. It ends once no
   * byte arrives for `timeoutMs`.
   */
  static async open(address: Address, timeoutMs: number, hello: Hello): Promise<Connection> {
    return new Connection(await dialled(address, timeoutMs), timeoutMs, hello);
  }

  /** Returns the `tls-server-end-point` data of the server's certificate, if it has any. */
  endPoint(): Uint8Array | undefined {
    if (!("getPeerX509Certificate" in this.#socket)) return undefined;
    const cert = (this.#socket as TLSSocket).getPeerX509Certificate();
    return cert && endPoint(new Uint8Array(cert.raw));
  }

  #write(bytes: Uint8Array): void {
    if (this.#ended !== undefined || this.#goodbye !== undefined) {
      const why = this.#ended?.message ?? "the client said Goodbye";
      throw new UnwrittenError(`the connection has ended: ${why}`, { cause: this.#ended });
    }
    this.#socket.write(bytes);
  }

  #framed(stream: number, kind: SentKind, body: Uint8Array = new Uint8Array()): Uint8Array {
    return framed(stream, kind, body, this.#largestSent);
  }

  /** Send a message of the handshake, `before` ahead of it. */
  send(kind: SentKind, body: Uint8Array, before: Uint8Array = new Uint8Array()): void {
    this.#write(new Uint8Array([...before, ...this.#framed(0, kind, body)]));
    if (kind === Sent.AuthResponse) this.#phase = "answered";
  }

  /** Returns the next message of the handshake. */
  next(): Promise<Message> {
    const held = this.#handshake.shift();
    if (held !== undefined) return Promise.resolve(held);
    return new Promise((resolve, reject) => {
      if (this.#ended !== undefined) return reject(this.#ended);
      this.#taker = { resolve, reject };
      this.#expect();
    });
  }

  /**
   * End the handshake: send frames of at most `sent` bytes, and read the server's own messages
   * on stream 0 with `control`.
   */
  ready(sent: number, control: Control): void {
    this.#largestSent = sent;
    this.#control = control;
    const early = this.#handshake;
    this.#handshake = [];
    this.#guarded(() => early.forEach((m) => this.#served(m)));
  }

  /**
   * Open a stream with a request, with Cancel on it in the same write when `cancelled`. Returns
   * the stream's id.
   */
  request(kind: SentKind, body: Uint8Array, handler: Handler, cancelled = false): number {
    if (this.#last === LAST_STREAM) {
      throw new UnwrittenError("the connection has opened every stream it may");
    }
    const stream = this.#last + 1;
    const cancel = cancelled ? this.#framed(stream, Sent.Cancel) : new Uint8Array();
    const frames = this.#framed(stream, kind, body);
    this.#write(
      written((w) => {
        w.fixed(frames);
        w.fixed(cancel);
      }),
    );
    this.#last = stream;
    this.#streams.set(stream, handler);
    this.#expect();
    return stream;
  }

  /** Send Cancel on `stream`, nothing once it has closed. */
  cancel(stream: number): void {
    if (this.#streams.has(stream)) this.#write(this.#framed(stream, Sent.Cancel));
  }

  /** Send Ping and wait for its Pong. */
  async ping(): Promise<void> {
    const nonce = whole(randomBytes(8), (r) => r.u64());
    this.#write(this.#framed(0, Sent.Ping, written((w) => w.u64(nonce))));
    return new Promise((resolve, reject) => {
      this.#pings.push({ nonce, resolve, reject });
      this.#expect();
    });
  }

  /** Send Goodbye and wait for the server to close the connection. */
  async goodbye(): Promise<void> {
    this.#write(this.#framed(0, Sent.Goodbye));
    return new Promise((resolve, reject) => {
      this.#goodbye = { resolve, reject };
      this.#expect();
    });
  }

  /** Close the connection without Goodbye. */
  close(): void {
    this.#end(new ConnectionError("closed", "the client closed the connection"));
  }

  /** Bound the wait of what was just sent, unless an earlier wait still runs. */
  #expect(): void {
    if (this.#timer === undefined) this.#watch();
  }

  /** Start the wait for the server's next byte anew, or none when nothing waits for one. */
  #watch(): void {
    clearTimeout(this.#timer);
    this.#timer = undefined;
    const waits = this.#streams.size + this.#pings.length > 0 || this.#taker || this.#goodbye;
    if (!waits || this.#ended !== undefined) return;
    this.#timer = setTimeout(() => {
      this.#end(new ConnectionError("timeout", `no byte arrived for ${this.#timeoutMs} ms`));
    }, this.#timeoutMs);
  }

  /** Run `take`, ending the connection when it throws. */
  #guarded(take: () => void): void {
    try {
      take();
    } catch (e) {
      const why = "a message does not read";
      this.#end(e instanceof AdtbError ? e : new MalformedError(why, { cause: e }));
    }
  }

  /** Returns whether a frame of `kind` may come on `stream` now, whether or not it is the last. */
  #takes(stream: number, kind: GotKind): boolean {
    if (stream !== 0) {
      return this.#phase === "open" && this.#streams.get(stream)?.takes(kind) === true;
    }
    if (kind === Got.Error) return true;
    switch (this.#phase) {
      case "greeted":
        return kind === Got.Ready || (kind === Got.AuthChallenge && this.#hello.scram);
      case "challenged":
        return false;
      case "answered":
        return kind === Got.Ready;
      case "open":
        return kind === Got.Push || (kind === Got.Pong && this.#pings.length > 0);
    }
  }

  #data(chunk: Uint8Array): void {
    if (this.#ended !== undefined) return;
    this.#guarded(() => {
      this.#frames.push(new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.length));
      const owed = new Map<number, number>();
      for (let f = this.#frames.next(); f !== undefined; f = this.#frames.next()) {
        if (!this.#takes(f.stream, f.kind)) {
          const kind = `0x${f.kind.toString(16)}`;
          throw new MalformedError(`stream ${f.stream} does not take the kind ${kind} now`);
        }
        if (f.kind === Got.ResultType || f.kind === Got.Rows) {
          owed.set(f.stream, (owed.get(f.stream) ?? 0) + f.body.length);
        }
        const m = this.#messages.push(f);
        if (m !== undefined) this.#message(m);
        if (this.#ended !== undefined) return;
      }
      for (const [stream, bytes] of owed) {
        if (bytes === 0 || !this.#streams.has(stream) || this.#goodbye !== undefined) continue;
        this.#write(this.#framed(stream, Sent.Credit, written((w) => w.u32(bytes))));
      }
    });
    this.#watch();
  }

  #message(m: Message): void {
    if (m.stream === 0) return this.#served(m);
    if (this.#streams.get(m.stream)?.message(m.kind, m.body) === true) {
      this.#streams.delete(m.stream);
    }
  }

  #served(m: Message): void {
    if (this.#control === undefined) {
      if (m.kind === Got.AuthChallenge) this.#phase = "challenged";
      if (m.kind === Got.Ready) {
        this.#phase = "open";
        // The frames of the same read may already be as large as the Hello accepts.
        this.#frames.most = this.#hello.accepted;
      }
      const taker = this.#taker;
      this.#taker = undefined;
      if (taker === undefined) this.#handshake.push(m);
      else taker.resolve(m);
      return;
    }
    if (m.kind === Got.Error) {
      const cause = this.#control.failure(m.body);
      const why = `the server ended the connection: ${cause.message}`;
      return this.#end(new ConnectionError("closed", why, { cause }));
    }
    if (m.kind === Got.Push) return this.#control.notice(m.body);
    const ping = m.kind === Got.Pong ? this.#pings[0] : undefined;
    if (ping === undefined || whole(m.body, (r) => r.u64()) !== ping.nonce) {
      throw new MalformedError("the server answers a Ping with another nonce");
    }
    this.#pings.shift();
    ping.resolve();
  }

  #end(error: AdtbError): void {
    if (this.#ended !== undefined) return;
    this.#ended = error;
    this.#watch();
    this.#socket.destroy();
    const goodbye = this.#goodbye;
    if (error instanceof ConnectionError && error.reason === "closed") goodbye?.resolve();
    else goodbye?.reject(error);
    this.#taker?.reject(error);
    for (const waiter of this.#pings.splice(0)) waiter.reject(error);
    for (const handler of this.#streams.values()) handler.fail(error);
    this.#streams.clear();
  }
}

