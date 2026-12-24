import { existsSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

import { generate } from "../../gen/generate.ts";
import { type Binding, type Bundle, type BundleCall, type Callable, readBundle } from "../../src/index.ts";

/** The directory of the SDK. */
const SDK = new URL("../../", import.meta.url).pathname;

/** The code generated for one bundle, imported. */
export interface Generated {
  readonly binding: Binding;
  /** Each call as the descriptor states it with the function generated for it, by ordinal. */
  readonly calls: ReadonlyMap<number, Made>;
}

export interface Made {
  readonly stated: BundleCall;
  readonly callable: Callable<unknown, unknown>;
}

/** Returns the function the module `code` exports for the call `stated`. */
function made(code: { readonly [name: string]: unknown }, stated: BundleCall): Made {
  const callable = code[stated.name] as Callable<unknown, unknown> | undefined;
  if (typeof callable !== "function" || callable.ordinal !== stated.ordinal) {
    throw new Error(`the generated code has no call ${stated.name} of the ordinal ${stated.ordinal}`);
  }
  return { stated, callable };
}

/** Generate the code of the descriptor `text` as the file `path` and import it. */
export async function generated(text: string, path: string): Promise<Generated> {
  const { calls }: Bundle = readBundle(text);
  writeFileSync(path, generate(text, join(SDK, "src/index.ts")));
  const code: { readonly [name: string]: unknown } = await import(path);
  return {
    binding: code["BINDING"] as Binding,
    calls: new Map(calls.map((stated) => [stated.ordinal, made(code, stated)])),
  };
}

/** Generate and import the code of each descriptor of the trace at `at`, by its bundle's name. */
export async function bundlesOf(at: string): Promise<Map<string, Generated>> {
  const [from, to] = [join(at, "bundles"), join(at, "generated-typescript")];
  rmSync(to, { recursive: true, force: true });
  mkdirSync(to, { recursive: true });
  const out = new Map<string, Generated>();
  for (const file of existsSync(from) ? readdirSync(from) : []) {
    const name = file.replace(/\.json$/, "");
    const one = await generated(readFileSync(join(from, file), "utf8"), join(to, `${name}.ts`));
    if (one.binding.bundle !== name) throw new Error(`${file} describes ${one.binding.bundle}`);
    out.set(name, one);
  }
  return out;
}

/** Write the files by which `tsc -p DIRECTORY` checks the generated code `files` as the SDK's. */
export function checkable(directory: string, files: readonly string[]): void {
  const types = join(SDK, "types/node.d.ts");
  const config = { extends: join(SDK, "tsconfig.json"), include: [], files: [...files, types] };
  writeFileSync(join(directory, "tsconfig.json"), JSON.stringify(config));
  writeFileSync(join(directory, "package.json"), '{ "type": "module" }');
}
