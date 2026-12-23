import { createHash, createHmac, pbkdf2, randomBytes, timingSafeEqual } from "node:crypto";

import { utf8 } from "./bytes.ts";
import { ConnectError } from "./errors.ts";

const NONCE_BYTES = 18;
const LEAST_ITERATIONS = 4096;
const MOST_ITERATIONS = 1_000_000;

const PLUS_HEADER = "p=tls-server-end-point,,";
const PLAIN_HEADER = "n,,";

const TO_UTF8 = new TextEncoder();

function base64(bytes: Uint8Array): string {
  return Buffer.from(bytes).toString("base64");
}

function unbase64(text: string): Uint8Array {
  const bytes = Buffer.from(text, "base64");
  if (bytes.toString("base64") !== text) throw refused("the server sent no canonical base64");
  return bytes;
}

function hmac(key: Uint8Array, data: string): Uint8Array {
  return createHmac("sha256", key).update(data).digest();
}

function refused(why: string): ConnectError {
  return new ConnectError("scram", why);
}

/**
 * Returns the client proof and the server signature of `password`, normalized to NFKC, over the
 * exchange's AuthMessage `auth`.
 */
export async function prove(
  password: string,
  salt: Uint8Array,
  iterations: number,
  auth: string,
): Promise<{ proof: Uint8Array; signature: Uint8Array }> {
  const salted = await new Promise<Uint8Array>((resolve, reject) => {
    pbkdf2(password.normalize("NFKC"), salt, iterations, 32, "sha256", (e, key) =>
      e === null ? resolve(key) : reject(e),
    );
  });
  const key = hmac(salted, "Client Key");
  const signature = hmac(createHash("sha256").update(key).digest(), auth);
  return {
    proof: key.map((b, i) => b ^ (signature[i] as number)),
    signature: hmac(hmac(salted, "Server Key"), auth),
  };
}

/** The client's side of one SCRAM-SHA-256 exchange, each step taken once. */
export class Scram {
  readonly #password: string;
  /** The `tls-server-end-point` data of the channel, undefined to bind none. */
  readonly #channel: Uint8Array | undefined;
  readonly #nonce: string;
  #signature: Uint8Array | undefined;
  #answered = false;

  constructor(password: string, channel?: Uint8Array, nonce: Uint8Array = randomBytes(NONCE_BYTES)) {
    this.#password = password;
    this.#channel = channel;
    this.#nonce = base64(nonce);
  }

  get #header(): string {
    return this.#channel === undefined ? PLAIN_HEADER : PLUS_HEADER;
  }

  get #bare(): string {
    return `n=,r=${this.#nonce}`;
  }

  first(): Uint8Array {
    return TO_UTF8.encode(this.#header + this.#bare);
  }

  /** Returns the client-final message answering the server-first message `challenge`. */
  async last(challenge: Uint8Array): Promise<Uint8Array> {
    if (this.#answered) throw refused("the server sent a second challenge");
    this.#answered = true;
    const text = utf8(challenge);
    const parts = /^r=([\x21-\x2b\x2d-\x7e]+),s=([^,]*),i=([1-9][0-9]{0,9})(?:,|$)/.exec(text);
    const [, nonce, salt, count] = parts ?? [];
    if (nonce === undefined || salt === undefined || count === undefined) {
      throw refused("the server's challenge is malformed");
    }
    if (!nonce.startsWith(this.#nonce) || nonce === this.#nonce) {
      throw refused("the server's nonce does not extend the client's");
    }
    const iterations = Number(count);
    if (iterations < LEAST_ITERATIONS || iterations > MOST_ITERATIONS) {
      throw refused(`the server asks for ${iterations} iterations`);
    }
    const header = TO_UTF8.encode(this.#header);
    const bound = Buffer.concat([header, this.#channel ?? new Uint8Array()]);
    const without = `c=${base64(bound)},r=${nonce}`;
    const auth = `${this.#bare},${text},${without}`;
    const proved = await prove(this.#password, unbase64(salt), iterations, auth);
    this.#signature = proved.signature;
    return TO_UTF8.encode(`${without},p=${base64(proved.proof)}`);
  }

  /** Check the server-final message `last`, which proves the server holds the verifier. */
  verify(last: Uint8Array): void {
    const [, signature] = /^v=([^,]*)$/.exec(utf8(last)) ?? [];
    const got = signature === undefined ? undefined : unbase64(signature);
    const want = this.#signature;
    if (!got || !want || got.length !== want.length || !timingSafeEqual(got, want)) {
      throw refused("the server does not prove it holds the role's verifier");
    }
  }
}
