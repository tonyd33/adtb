// Write the TypeScript source of the calls of a bundle from its descriptor, which `adtb describe`
// writes, to `--out FILE` or to standard output.
//
//     node gen/main.ts DESCRIPTOR [--sdk SPECIFIER] [--out FILE]
//
// The code imports the SDK by SPECIFIER, by default `adtb`. Exits with 2, writing nothing, when it
// generates none.

import { readFileSync, writeFileSync } from "node:fs";
import { parseArgs } from "node:util";

import { generate } from "./generate.ts";

try {
  const { values, positionals } = parseArgs({
    options: { sdk: { type: "string" }, out: { type: "string" } },
    allowPositionals: true,
  });
  const [descriptor, ...more] = positionals;
  if (descriptor === undefined || more.length > 0) {
    throw new Error("usage: gen/main.ts DESCRIPTOR [--sdk SPECIFIER] [--out FILE]");
  }
  const code = generate(readFileSync(descriptor, "utf8"), values["sdk"]);
  if (values["out"] === undefined) process.stdout.write(code);
  else writeFileSync(values["out"], code);
} catch (e) {
  process.stderr.write(`adtb: ${e instanceof Error ? e.message : String(e)}\n`);
  process.exitCode = 2;
}
