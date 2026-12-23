import assert from "node:assert/strict";
import { test } from "node:test";

import { MalformedError } from "../../src/errors.ts";
import { type Frame, Frames, Messages, Sent, framed } from "../../src/frames.ts";
import { hex, shown } from "../hex.ts";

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

test("a message that changes its kind or outgrows the bound is malformed", () => {
  const part = (stream: number, kind: 0x51 | 0x54, size: number): Frame => ({
    stream,
    kind,
    more: true,
    body: new Uint8Array(size),
  });
  const changed = new Messages();
  changed.push(part(1, 0x51, 1));
  assert.throws(() => changed.push(part(1, 0x54, 1)), MalformedError);
  const bounded = new Messages(8);
  bounded.push(part(1, 0x51, 5));
  bounded.push(part(2, 0x51, 3));
  assert.throws(() => bounded.push(part(2, 0x51, 1)), MalformedError);
});
