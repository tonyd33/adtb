import assert from "node:assert/strict";
import { createHmac, pbkdf2Sync } from "node:crypto";
import { type Socket, createServer } from "node:net";
import { join } from "node:path";

import { concat, written } from "../src/bytes.ts";
import { Client, type ClientOptions } from "../src/client.ts";
import { hex, shown } from "./hex.ts";
import { removed, scratch } from "./scratch.ts";

/** A frame the client sent. */
export interface Asked {
  readonly kind: number;
  readonly stream: number;
  readonly body: Uint8Array;
}

/** Returns a frame, with `more` when another of its message follows. */
export function frame(kind: number, stream: number, body: Uint8Array, more = false): Uint8Array {
  return written((w) => {
    w.u32(body.length);
    w.u32(stream);
    w.u8(kind);
    w.u8(more ? 1 : 0);
    w.u16(0);
    w.fixed(body);
  });
}

/** Returns the body of a Ready of protocol 1.0 with no features, codec or limits. */
export function ready(edition = "2026-10", minor = 0, final: Uint8Array = new Uint8Array()): Uint8Array {
  return written((w) => {
    w.u16(1);
    w.u16(minor);
    w.fixed(hex("00 00"));
    w.u32(16384);
    w.u32(8);
    w.u64(1n);
    w.text("fake");
    w.text(edition);
    w.bytes(final);
    w.u8(0);
    w.i64(30_000_000n);
    w.fixed(hex("00 00 00"));
  });
}

/** Returns the nonce of the SCRAM `hello`. */
function nonceOf(hello: Asked): string {
  const nonce = /n,,n=,r=([A-Za-z0-9+/]{24})/.exec(Buffer.from(hello.body).toString("utf8"))?.[1];
  assert.ok(nonce !== undefined, "a Hello with a SCRAM client-first message");
  return nonce;
}

function serverFirst(hello: Asked): string {
  return `r=${nonceOf(hello)}more,s=AAAA,i=4096`;
}

/** Returns the frame of a challenge of 4096 rounds that extends the nonce of the SCRAM `hello`. */
export function challenge(hello: Asked): Uint8Array {
  const first = new TextEncoder().encode(serverFirst(hello));
  return frame(0x40, 0, written((w) => w.bytes(first)));
}

/** Returns the server-final message proving the verifier of `password` after `challenge(hello)`. */
export function proof(password: string, hello: Asked): Uint8Array {
  const nonce = nonceOf(hello);
  const auth = `n=,r=${nonce},${serverFirst(hello)},c=biws,r=${nonce}more`;
  const salted = pbkdf2Sync(password, new Uint8Array(3), 4096, 32, "sha256");
  const key = createHmac("sha256", salted).update("Server Key").digest();
  const signature = createHmac("sha256", key).update(auth).digest();
  return new TextEncoder().encode(`v=${Buffer.from(signature).toString("base64")}`);
}

/** Returns the body of an End of `rows` rows, one attempt and the commit position 7/9. */
export function end(rows: number): Uint8Array {
  return written((w) => {
    w.u64(BigInt(rows));
    w.fixed(hex("01 01 07 00 00 00 00 00 00 00 09 00 00 00 00 00 00 00 05 00 00 00 00 00 00 00 00 00"));
  });
}

export const END = end(0);
export const TXN = hex("2a 00 00 00 00 00 00 00");

/**
 * Run `run` with a client of a server that answers the Hello with `hello` and each frame after it
 * with what `answer` returns for it, and return every frame the client sent. An `answer` of null closes the
 * connection. `run` is also given what settles once a client closed the first connection.
 */
export async function against(
  answer: (asked: Asked) => Uint8Array | null,
  run: (client: () => Promise<Client>, closed: Promise<void>) => Promise<void>,
  hello: Uint8Array | ((asked: Asked) => Uint8Array) = frame(0x41, 0, ready()),
  options: Partial<ClientOptions> = {},
): Promise<Asked[]> {
  const directory = scratch();
  const path = join(directory, "s");
  const asked: Asked[] = [];
  const sockets: Socket[] = [];
  let gone = (): void => {};
  const closed = new Promise<void>((resolve) => (gone = resolve));
  const server = createServer((socket) => {
    sockets.push(socket);
    let held: Uint8Array = new Uint8Array();
    let greeted = false;
    socket.on("error", () => {});
    socket.on("close", gone);
    socket.on("data", (chunk) => {
      held = concat([held, chunk]);
      if (!greeted) {
        if (held.length < 4) return;
        assert.equal(shown(held.subarray(0, 4)), "61647400");
        held = held.subarray(4);
      }
      while (held.length >= 12) {
        const view = new DataView(held.buffer, held.byteOffset);
        const end = 12 + view.getUint32(0, true);
        if (held.length < end) break;
        const body = held.slice(12, end);
        const one = { kind: view.getUint8(8), stream: view.getUint32(4, true), body };
        held = held.subarray(end);
        asked.push(one);
        const reply = greeted ? answer(one) : typeof hello === "function" ? hello(one) : hello;
        greeted = true;
        if (reply === null) return socket.end();
        socket.write(reply);
      }
    });
  });
  await new Promise<void>((listening) => server.listen(path, listening));
  const clients: Client[] = [];
  try {
    await run(async () => {
      const made = await Client.connect({
        address: { unix: path },
        role: "web",
        auth: { mechanism: "peer" },
        ...options,
      });
      clients.push(made);
      return made;
    }, closed);
  } finally {
    for (const c of clients) c.close();
    for (const s of sockets) s.destroy();
    await new Promise<void>((stopped) => server.close(stopped));
    removed(directory);
  }
  return asked;
}
