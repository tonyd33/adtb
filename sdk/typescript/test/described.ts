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

/** Returns `v` as a descriptor's JSON holds it, a type that states no arguments with none. */
function text(_: string, v: unknown): unknown {
  if (typeof v === "bigint") return String(v);
  const type = typeof v === "object" && v !== null && "kind" in v && "name" in v;
  const applies = type && ["record", "sum", "newtype"].includes(v.kind as string);
  return applies && !("args" in v) ? { ...v, args: [] } : v;
}

/** Returns the descriptor of the bundle `web-1.0` of `calls`, `changes` made to it. */
export function described(calls: readonly Stated[], changes: object = {}): string {
  const bundle = {
    name: "web-1.0",
    pins: { position: "7", hash: "0a".repeat(32) },
    catalog: null,
    calls: calls.map((c, i) => ({ ordinal: i + 1, kind: "query", params: [], ...c })),
  };
  return JSON.stringify({ ...JSON.parse(EDITION), bundle, ...changes }, text);
}
