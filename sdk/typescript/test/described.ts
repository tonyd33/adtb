import { readFileSync } from "node:fs";

import type { Type } from "../src/index.ts";

const EDITION = readFileSync(new URL("../../editions/2026-10.json", import.meta.url), "utf8");

/** A call of a descriptor, its ordinal its place from 1. */
export interface Stated {
  readonly name: string;
  readonly kind?: "query" | "txn" | "fn";
  readonly params?: readonly { readonly name: string; readonly type: Type }[];
  readonly result: Type;
}

/** Returns the descriptor of the bundle `web-1.0` of `calls`, `changes` made to it. */
export function described(calls: readonly Stated[], changes: object = {}): string {
  const bundle = {
    name: "web-1.0",
    pins: { position: "7", hash: "0a".repeat(32) },
    catalog: null,
    calls: calls.map((c, i) => ({ ordinal: i + 1, kind: "query", params: [], ...c })),
  };
  const text = (_: string, v: unknown): unknown => (typeof v === "bigint" ? String(v) : v);
  return JSON.stringify({ ...JSON.parse(EDITION), bundle, ...changes }, text);
}
