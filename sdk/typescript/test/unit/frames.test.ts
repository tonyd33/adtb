import assert from "node:assert/strict";
import { test } from "node:test";
import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";

import { MalformedError } from "../../src/errors.ts";
import { type Frame, Frames, Messages, Sent, framed } from "../../src/frames.ts";
import { hex, shown } from "../hex.ts";

setFlagsFromString("--expose-gc");
/** Collects garbage, so memory in use counts what is reachable alone. */
const collect = runInNewContext("gc") as () => void;

function cut(bytes: Uint8Array, sizes: number): Frame[] {
  const frames = new Frames();
  const out: Frame[] = [];
  for (let at = 0; at < bytes.length; at += sizes) {
    frames.push(bytes.subarray(at, at + sizes));
    for (let f = frames.next(); f !== undefined; f = frames.next()) out.push(f);
  }
  return out;
}

test("a message is written as frames of the header the specification lays out", () => {
  const call = framed(7, Sent.Call, hex("61 62 63"), 65536);
  assert.equal(shown(call), shown(hex("03 00 00 00 07 00 00 00 10 00 00 00 61 62 63")));
  assert.equal(
    shown(framed(1, Sent.Call, hex("61 62 63"), 2)),
    shown(hex("02 00 00 00 01 00 00 00 10 01 00 00 61 62", "01 00 00 00 01 00 00 00 10 00 00 00 63")),
  );
  assert.equal(shown(framed(0, Sent.Goodbye, hex(""), 2)), shown(hex("00 00 00 00 00 00 00 00 06 00 00 00")));
});

test("frames read alike however their bytes are cut", () => {
  const bytes = hex(
    "02 00 00 00 01 00 00 00 51 01 00 00 61 62",
    "01 00 00 00 02 00 00 00 54 00 00 00 7a",
    "00 00 00 00 01 00 00 00 51 01 00 00",
    "01 00 00 00 01 00 00 00 51 00 00 00 63",
  );
  for (let size = 1; size <= bytes.length; size++) {
    const messages = new Messages();
    const got = cut(bytes, size).flatMap((f) => messages.push(f) ?? []);
    assert.deepEqual(
      got.map((m) => [m.stream, m.kind, shown(m.body)]),
      [
        [2, 0x54, "7a"],
        [1, 0x51, "616263"],
      ],
      `${size} bytes at once`,
    );
  }
});

test("a header is refused by itself for its kind, stream, length, flags or reserved field", () => {
  const streamed = [0x50, 0x51, 0x54, 0x55, 0x56];
  const control = [0x40, 0x41, 0x42, 0x43, 0x55];
  let accepted = 0;
  for (let kind = 0; kind < 256; kind++) {
    for (const stream of [0, 1]) {
      const bytes = hex("01 00 00 00", `0${stream} 00 00 00`, kind.toString(16).padStart(2, "0"), "00 00 00");
      if ((stream === 0 ? control : streamed).includes(kind)) {
        assert.deepEqual(cut(bytes, 12), []);
        accepted += 1;
      } else {
        assert.throws(() => cut(bytes, 12), MalformedError, `kind ${kind} on stream ${stream}`);
      }
    }
  }
  assert.equal(accepted, 10);
  for (const header of [
    "01 40 00 00 01 00 00 00 51 00 00 00",
    "00 00 00 00 01 00 00 00 51 02 00 00",
    "00 00 00 00 01 00 00 00 51 04 00 00",
    "00 00 00 00 01 00 00 00 51 00 01 00",
    "00 00 00 00 01 00 00 00 51 00 00 01",
  ]) {
    assert.throws(() => cut(hex(header), 12), MalformedError, header);
  }
});

test("inside a message, only an Error or an End stating `incomplete` ends the stream", () => {
  const whole = hex("00 00 00 00 00 00 00 00 01 00 00 00");
  const incomplete = hex("00 00 00 00 00 00 00 00 01 00 00 01 01 00");
  let ended = 0;
  for (const kind of [0x50, 0x54, 0x55, 0x56] as const) {
    for (const body of [whole, incomplete]) {
      for (let cut = 0; cut <= body.length; cut++) {
        const messages = new Messages();
        messages.push({ stream: 2, kind: 0x51, more: true, body: hex("01") });
        messages.push({ stream: 1, kind: 0x51, more: true, body: hex("01 01") });
        const push = (): unknown => {
          messages.push({ stream: 1, kind, more: true, body: body.subarray(0, cut) });
          return messages.push({ stream: 1, kind, more: false, body: body.subarray(cut) });
        };
        if (kind === 0x55 || (kind === 0x54 && body === incomplete)) {
          assert.deepEqual(push(), { stream: 1, kind, body: Uint8Array.from(body) });
          const other = messages.push({ stream: 2, kind: 0x51, more: false, body: hex("61") });
          assert.deepEqual(other, { stream: 2, kind: 0x51, body: hex("01 61") });
          ended += 1;
        } else {
          assert.throws(push, MalformedError, `kind ${kind} split at ${cut}`);
        }
      }
    }
  }
  assert.equal(ended, 13 + 15 + 15);
});

test("a message of a million frames, and a frame of as many reads, hold about their bytes", () => {
  const many = 1_000_000;
  const chunk = new Uint8Array(65536);
  const held = (): number => {
    collect();
    const { heapUsed, arrayBuffers } = process.memoryUsage();
    return heapUsed + arrayBuffers;
  };
  const messages = new Messages();
  let before = held();
  for (let i = 0; i < many; i++) {
    messages.push({ stream: 1, kind: 0x51, more: true, body: chunk.subarray(i % 65536, (i % 65536) + 1) });
  }
  const joined = held() - before;
  assert.equal(messages.push({ stream: 1, kind: 0x51, more: false, body: hex("") })?.body.length, many);
  const frames = new Frames();
  frames.most = many;
  before = held();
  frames.push(hex("40 42 0f 00 01 00 00 00 51 00 00 00"));
  for (let i = 0; i < many; i++) {
    assert.equal(frames.next(), undefined);
    frames.push(chunk.subarray(i % 65536, (i % 65536) + 1));
  }
  const cut = held() - before;
  assert.equal(frames.next()?.body.length, many);
  for (const [what, bytes] of [["message", joined], ["frame", cut]] as const) {
    assert.ok(bytes < 32 * many, `a ${what} of ${many} bytes holds ${bytes}`);
  }
});

test("a message that changes its kind or outgrows the bound is malformed", () => {
  const part = (stream: number, kind: 0x50 | 0x51, size: number): Frame => ({
    stream,
    kind,
    more: true,
    body: new Uint8Array(size),
  });
  const changed = new Messages();
  changed.push(part(1, 0x51, 1));
  assert.throws(() => changed.push(part(1, 0x50, 1)), MalformedError);
  const bounded = new Messages(8);
  bounded.push(part(1, 0x51, 5));
  bounded.push(part(2, 0x51, 3));
  assert.throws(() => bounded.push(part(2, 0x51, 1)), MalformedError);
});
