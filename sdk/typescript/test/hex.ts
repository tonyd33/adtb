import assert from "node:assert/strict";

/** Returns the bytes the hexadecimal of `parts` spells, spaces aside. */
export function hex(...parts: string[]): Uint8Array {
  const text = parts.join("").replaceAll(" ", "");
  assert.ok(/^([0-9a-f]{2})*$/.test(text), `no hexadecimal: ${text}`);
  return new Uint8Array(Buffer.from(text, "hex"));
}

export function shown(bytes: Uint8Array): string {
  return Buffer.from(bytes).toString("hex");
}
