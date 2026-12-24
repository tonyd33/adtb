import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";

import { generate } from "../../gen/generate.ts";
import { type Argument, type Callable, DescriptorError, type Host, type Type, type Value } from "../../src/index.ts";
import { generated, checkable } from "../corpus/generated.ts";
import { type Stated, described } from "../described.ts";
import { hex, shown } from "../hex.ts";
import { removed, scratch } from "../scratch.ts";
import { BOOL, I64, TEXT, VALUES, option } from "../values.ts";

const SDK = new URL("../../", import.meta.url).pathname;
const MAIN = join(SDK, "gen/main.ts");

function ran(program: string, args: readonly string[]): { status: number | null; stdout: string; stderr: string } {
  const options = { input: "", encoding: "utf8", timeout: 60_000, killSignal: "SIGKILL" } as const;
  const out = spawnSync(program, args, options);
  assert.equal(out.error, undefined, `${program} does not run`);
  return out;
}

/** Run `run` with a directory of its own. */
async function within(run: (directory: string) => void | Promise<void>): Promise<void> {
  const directory = scratch();
  try {
    await run(directory);
  } finally {
    removed(directory);
  }
}

/** Fail unless `tsc` accepts each of `files` under `directory` as it does the SDK's sources. */
function typed(directory: string, files: readonly string[]): void {
  checkable(directory, files.map((file) => join(directory, file)));
  const { status, stdout } = ran("tsc", ["-p", directory]);
  assert.equal(status, 0, stdout);
}

function key(relation: string, ctors: readonly bigint[], value: Type = I64): Type {
  return { kind: "key", relation, ctors, value };
}

function record(name: string, fields: { readonly [name: string]: Type }): Type {
  return { kind: "record", name, fields: Object.entries(fields).map(([name, type]) => ({ name, type })) };
}

const PET: Type & { kind: "sum" } = {
  kind: "sum",
  name: "shelter::Pet",
  ctors: [
    { tag: 1030n, name: "Cat", fields: [{ name: "lives", type: I64 }] },
    { tag: 1031n, name: "Dog", fields: [{ name: "chip", type: option(TEXT) }] },
    { tag: 1032n, name: "Fish", fields: [] },
  ],
};
const EMAIL: Type = { kind: "newtype", name: "shelter::Email", inner: TEXT };
const PETS = "shelter::pets";

const SHELTER: readonly Stated[] = [
  { name: "cats", result: { kind: "set", element: { ...PET, ctors: PET.ctors.slice(0, 1) } } },
  {
    name: "adopt",
    kind: "txn",
    params: [
      { name: "pet", type: key(PETS, [1030n]) },
      { name: "by", type: record("", { name: TEXT, email: EMAIL }) },
    ],
    result: key(PETS, [1031n, 1030n]),
  },
  { name: "kinds", result: { kind: "set", element: { ...PET, ctors: PET.ctors.map((c) => ({ ...c, fields: [] })) } } },
  { name: "every", result: { kind: "set", element: record("", { pet: PET, kept: BOOL }) } },
];

const SHELTER_CODE = `// Written by the generator of adtb's TypeScript SDK from the descriptor of a bundle. Do not edit.

import * as adtb from "adtb";

export const BINDING: adtb.Binding = {
  bundle: "web-1.0",
  pins: adtb.version(7n, "${"0a".repeat(32)}"),
  edition: "2026-10",
};

const wire = new adtb.Wire(BINDING);

export type Pet =
  | { readonly $ctor: "Cat"; readonly lives: bigint }
  | { readonly $ctor: "Dog"; readonly chip: string | null }
  | { readonly $ctor: "Fish" };
export const Pet = wire.sum<Pet>("shelter::Pet", {
  Cat: [1030n, { lives: wire.base("I64") }],
  Dog: [1031n, { chip: wire.option(wire.base("Text")) }],
  Fish: [1032n, {}],
});

export const cats: adtb.Callable<
  null,
  readonly Extract<Pet, { readonly $ctor: "Cat" }>[]
> = wire.call("query", 1, null, wire.set(Pet.only("Cat")));

export type PetsKey<Ctors extends 1030n | 1031n = 1030n | 1031n> = adtb.Key<
  "shelter::pets",
  Ctors,
  bigint
>;
export const PetsKey = wire.key("shelter::pets", [1030n, 1031n], wire.base("I64"));

export type Email = adtb.Newtype<"shelter::Email", string>;
export const Email = wire.newtype("shelter::Email", wire.base("Text"));

export interface AdoptByArg {
  readonly name: string;
  readonly email: Email;
}
export const AdoptByArg = wire.record<AdoptByArg>("", { name: wire.base("Text"), email: Email });

export const adopt: adtb.Callable<
  { readonly pet: PetsKey<1030n>; readonly by: AdoptByArg },
  PetsKey
> = wire.call("txn", 2, { pet: PetsKey.only(1030n), by: AdoptByArg }, PetsKey);

export const kinds: adtb.Callable<null, readonly ("Cat" | "Dog" | "Fish")[]> = wire.call(
  "query",
  3,
  null,
  wire.set(
    wire.literals<"Cat" | "Dog" | "Fish">("shelter::Pet", { Cat: 1030n, Dog: 1031n, Fish: 1032n }),
  ),
);

export interface EveryRow {
  readonly pet: Pet;
  readonly kept: boolean;
}
export const EveryRow = wire.record<EveryRow>("", { pet: Pet, kept: wire.bool() });

export const every: adtb.Callable<null, readonly EveryRow[]> = wire.call(
  "query",
  4,
  null,
  wire.set(EveryRow),
);
`;

test("generated code reads as a person would write it, the same for the same descriptor", () => {
  const code = generate(described(SHELTER));
  assert.equal(code, SHELTER_CODE);
  assert.equal(generate(described(SHELTER)), code);
});

test("each type's host type is that of the table, and its value reads and writes as specified", async () => {
  await within(async (directory) => {
    const calls = VALUES.map(([type], i) => ({
      name: `q${i}`,
      params: [{ name: "given", type }],
      result: type,
    }));
    const { calls: made } = await generated(described(calls), join(directory, "all.ts"));
    for (const [i, [, value, bytes]] of VALUES.entries()) {
      const { callable } = made.get(i + 1) ?? assert.fail(`no call ${i + 1}`);
      const host = callable.result as Host<Value>;
      assert.deepEqual(host.decode(hex(bytes)), value, `value ${i}`);
      assert.equal(shown(host.encode(value)), shown(hex(bytes)), `value ${i}`);
      const { args } = callable as Callable<{ readonly given: Value }, Value>;
      assert.equal(shown(args.encode({ given: value })), shown(hex(bytes)), `argument ${i}`);
    }
    const checks = VALUES.map(
      ([, , , host], i) => `const c${i}: Same<typeof all.q${i}, ${host}> = [true, true];\nvoid c${i};\n`,
    );
    const same =
      "type Is<A, B> = (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2 ? true : false;\n" +
      "type Same<C, H> = C extends adtb.Callable<{ readonly given: infer A }, infer R> ? [Is<A, H>, Is<R, H>] : false;\n";
    const imports = `import type * as adtb from "${join(SDK, "src/index.ts")}";\nimport * as all from "./all.ts";\n`;
    writeFileSync(join(directory, "checks.ts"), imports + same + checks.join(""));
    typed(directory, ["all.ts", "checks.ts"]);
  });
});

test("a key or a newtype is taken only where its own type is due", async () => {
  await within((directory) => {
    writeFileSync(join(directory, "shelter.ts"), generate(described(SHELTER), join(SDK, "src/index.ts")));
    const uses = (body: string): string =>
      `import type { Client } from "${join(SDK, "src/index.ts")}";\n` +
      `import { Email, Pet, PetsKey, adopt } from "./shelter.ts";\n` +
      `export async function use(client: Client): Promise<PetsKey> {\n${body}\n}\n`;
    const by = `const by = { name: "ann", email: Email.of("a@example.com") };\n`;
    const right = [
      `${by}const wider: PetsKey = PetsKey.only(1030n).of(7n);`,
      `const fish: "Fish" = Pet.only("Fish").decode(new Uint8Array());`,
      "void [wider, fish];",
      "return (await adopt(client, { pet: PetsKey.only(1030n).of(7n), by })).value;",
    ].join("\n");
    writeFileSync(join(directory, "right.ts"), uses(right));
    typed(directory, ["shelter.ts", "right.ts"]);
    const wrong = [
      ["a bare value as a key", `${by}return (await adopt(client, { pet: 7n, by })).value;`],
      ["a key of another constructor", `${by}return (await adopt(client, { pet: PetsKey.of(7n), by })).value;`],
      ["a bare text as an email", right.replace('Email.of("a@example.com")', '"a@example.com"')],
      ["an argument missing", right.replace(", by })", " })")],
      ["an email as a key", `return Email.of("a");`],
    ] as const;
    for (const [i, [, body]] of wrong.entries()) writeFileSync(join(directory, `wrong${i}.ts`), uses(body));
    checkable(directory, wrong.map((_, i) => join(directory, `wrong${i}.ts`)));
    const { stdout } = ran("tsc", ["-p", directory]);
    for (const [i, [what]] of wrong.entries()) assert.ok(stdout.includes(`wrong${i}.ts(`), `${what}: ${stdout}`);
  });
});

/** Each type argument, what it adds to the name of a type applied to it, and the type so written. */
const ARGUMENTS: readonly (readonly [Argument, string, string])[] = [
  [{ kind: "I64" }, "I64", "I64"],
  [{ kind: "Decimal", scale: 2 }, "Decimal2", "(Decimal 2)"],
  [{ kind: "record", fields: [] }, "Unit", "()"],
  [
    { kind: "record", fields: [{ name: "id", type: { kind: "I64" } }, { name: "full_name", type: { kind: "Text" } }] },
    "IdFullName",
    "({ id: I64, full_name: Text })",
  ],
  [
    {
      kind: "sum",
      ctors: [
        { tag: 1n, name: "Found", fields: [{ name: "id", type: { kind: "I64" } }] },
        { tag: 2n, name: "Lost", fields: [] },
      ],
    },
    "FoundLost",
    "(Found { id: I64 } | Lost)",
  ],
  [{ kind: "set", element: { kind: "Text" } }, "SetText", "(Set Text)"],
  [{ kind: "key", relation: "a::old_pets", ctors: null }, "OldPetsKey", "(Key a::old_pets)"],
  [{ kind: "key", relation: "a::pets", ctors: ["Cat"] }, "PetsKeyCat", "(Key a::pets.Cat)"],
  [{ kind: "tag", of: declared("a::Pet") }, "TagPet", "(Tag a::Pet)"],
  [declared("prelude::Bool"), "Bool", "prelude::Bool"],
  [declared("a::Pet", [], ["Cat", "Dog"]), "PetCatDog", "(a::Pet.(Cat | Dog))"],
  [declared("a::Box", [declared("prelude::Option", [{ kind: "Text" }])]), "BoxOptionText", "(a::Box (prelude::Option Text))"],
];

function declared(name: string, args: readonly Argument[] = [], ctors: readonly string[] | null = null): Argument {
  return { kind: "declared", name, args, ctors };
}

test("each instance of a parametric type takes its name and its arguments' names, in order", async () => {
  await within((directory) => {
    const page = (args: readonly Argument[], held: Type): Type => ({ ...record("a::Page", { held }), args }) as Type;
    const calls = ARGUMENTS.map(([arg], i): Stated => ({
      name: `q${i}`,
      result: page([arg, { kind: "Text" }], i % 2 === 0 ? I64 : TEXT),
    }));
    const id = (arg: Argument): Type => ({ kind: "newtype", name: "a::Id", args: [arg], inner: I64 });
    const ids = record("", { cat: id(declared("a::Cat")), dog: id(declared("a::Dog")) });
    const code = generate(
      described([...calls, { name: "adopt", params: [{ name: "of", type: ids }], result: I64 }]),
      join(SDK, "src/index.ts"),
    );
    for (const [i, [, name]] of ARGUMENTS.entries()) {
      const held = i % 2 === 0 ? "bigint" : "string";
      assert.ok(code.includes(`export interface Page${name}Text {\n  readonly held: ${held};\n}\n`), name);
      assert.ok(code.includes(`export const q${i}: adtb.Callable<null, Page${name}Text> =`), name);
    }
    writeFileSync(join(directory, "pages.ts"), code);
    const uses = (cat: string): string =>
      `import { AdoptOfArg, IdCat, IdDog } from "./pages.ts";\n` +
      `export const of: AdoptOfArg = { cat: ${cat}.of(1n), dog: IdDog.of(2n) };\nvoid IdCat;\n`;
    writeFileSync(join(directory, "right.ts"), uses("IdCat"));
    typed(directory, ["pages.ts", "right.ts"]);
    writeFileSync(join(directory, "wrong.ts"), uses("IdDog"));
    checkable(directory, [join(directory, "wrong.ts")]);
    const { stdout } = ran("tsc", ["-p", directory]);
    assert.ok(/wrong\.ts\(\d+,\d+\): error TS2322: /.test(stdout), stdout);
  });
  for (const [arg, name, written] of ARGUMENTS) {
    const applied = { ...record("a::Box", { a: TEXT }), args: [arg] } as Type;
    const both = record("", { one: applied, other: record(`b::Box${name}`, {}) });
    assert.throws(() => generate(described([{ name: "q", result: both }])), {
      name: "DescriptorError",
      message: `the type "a::Box ${written}" and the type "b::Box${name}" both take the name Box${name}`,
    });
  }
});

/** The reserved words of ECMAScript and the words TypeScript gives a meaning. */
const WORDS =
  "abstract accessor any arguments as asserts assert async await bigint boolean break case catch class const " +
  "constructor continue debugger declare default defer delete do else enum eval export extends false finally for " +
  "from function get global globalThis if implements import in infer instanceof interface intrinsic is keyof let " +
  "module namespace never new null number object of out override package private protected public readonly " +
  "require return satisfies set static string super switch symbol then this throw true try type typeof undefined " +
  "union unique unknown using var void while with yield exports name length prototype";

test("a call takes every word TypeScript lets it, and each other is refused by name", async () => {
  await within((directory) => {
    const taken: Stated[] = [];
    const refused: string[] = [];
    for (const name of WORDS.split(" ")) {
      const call = { name, params: [{ name, type: record("", { [name]: TEXT }) }], result: TEXT };
      try {
        generate(described([call]));
        taken.push(call);
      } catch (e) {
        assert.ok(e instanceof DescriptorError, String(e));
        const why = `the query "${name}" takes the name ${name}, which TypeScript reserves`;
        assert.equal(e.message, why);
        refused.push(name);
      }
    }
    for (const word of ["await", "class", "delete", "let", "static", "then", "undefined", "yield"]) {
      assert.ok(refused.includes(word), word);
    }
    writeFileSync(join(directory, "words.ts"), generate(described(taken), join(SDK, "src/index.ts")));
    typed(directory, ["words.ts"]);
    assert.ok(taken.length >= 40, `${taken.length} words taken`);
  });
});

test("a descriptor no code is generated for is refused by what it holds, and no file is written", async () => {
  const one = (result: Type, name = "q"): Stated => ({ name, result });
  const sum = (name: string, fields: Type): Type => ({
    ...{ kind: "sum", name },
    ctors: [{ tag: 1040n, name: "A", fields: [{ name: "a", type: fields }] }],
  });
  const fields = [{ name: "a", type: TEXT }];
  const retagged: Type = { kind: "sum", name: "a::S", ctors: [{ tag: 1040n, name: "B", fields }] };
  const refused: readonly (readonly [string, string])[] = [
    [described([one(TEXT), one(I64)]), 'the query "q" and the query "q" both take the name q'],
    [
      described([one(record("", { a: record("a::T", {}), b: record("b::T", {}) }))]),
      'the type "a::T" and the type "b::T" both take the name T',
    ],
    [
      described([one(record("", { a: record("a::Q_row", { x: TEXT }) })), one(record("a::QValue", {}), "r")]),
      'an anonymous record and the type "a::QValue" both take the name QValue',
    ],
    [described([one(record("a::Page", { x: TEXT })), one(record("a::Page", { x: I64 }), "r")]), '"a::Page" names two types'],
    [described([one(sum("a::S", TEXT)), one(sum("a::S", I64), "r")]), '"a::S" names two types'],
    [described([one(sum("a::S", TEXT)), one(retagged, "r")]), '"a::S" names two types'],
    [described([one(sum("a::S", TEXT)), one(record("a::S", {}), "r")]), '"a::S" names two types'],
    [described([one(record("a::S", {})), one(sum("a::S", TEXT), "r")]), '"a::S" names two types'],
    [described([one(key("a::r", [1n])), one(key("a::r", [1n], TEXT), "r")]), 'the key of "a::r" names two types'],
    [described([one(record("a::Uint8Array", {}))]), 'the type "a::Uint8Array" takes the name Uint8Array, which generated code uses'],
    [described([one(TEXT, "wire")]), 'the query "wire" takes the name wire, which generated code uses'],
    [described([one(TEXT, "a;b")]), 'the name of the query "a;b" "a;b" is no identifier'],
    [described([one(record("", { "a b": TEXT }))]), 'the field "a b" is no identifier'],
    [described([one(record("T", {}))]), 'the type "T" is not named MODULE::NAME'],
    [described([one(TEXT)], { edition: "2099-01" }), 'this SDK does not implement the edition "2099-01"'],
    [described([one(TEXT)], { version: 2 }), "the descriptor's version is not one of 3"],
    [described([one({ kind: "Interval" } as unknown as Type)]), "a type is of no kind this client knows"],
    [
      described([one({ kind: "sum", name: "prelude::Bool", ctors: [{ tag: 2n, name: 'T"', fields: [] }] })]),
      'the name "T\\"" is no name of a descriptor',
    ],
    ...['web-1.0\n*/', "web", "web-", "Web-1", "1-1", "web-1.x", ""].map(
      (name) =>
        [
          described([]).replace('"web-1.0"', () => JSON.stringify(name)),
          `the bundle's name ${JSON.stringify(name)} is no FAMILY-VERSION`,
        ] as const,
    ),
    [described([]).replace('"True":"2"', '"True":"3"'), "the constructor ids of Bool or Option are not those of 2026-10"],
  ];
  for (const [text, why] of refused) {
    assert.throws(() => generate(text), { name: "DescriptorError", message: why }, why);
  }
  await within((directory) => {
    const [from, to] = [join(directory, "d.json"), join(directory, "out.ts")];
    const [[text, why] = ["", ""]] = refused;
    writeFileSync(from, text);
    const main = (...args: string[]) => {
      const { status, stdout, stderr } = ran(process.execPath, [MAIN, ...args]);
      return [status, stdout, stderr, existsSync(to)];
    };
    assert.deepEqual(main(from, "--out", to), [2, "", `adtb: ${why}\n`, false]);
    assert.deepEqual(main(from), [2, "", `adtb: ${why}\n`, false]);
    const usage = "adtb: usage: gen/main.ts DESCRIPTOR [--sdk SPECIFIER] [--out FILE]\n";
    assert.deepEqual(main(), [2, "", usage, false]);
    writeFileSync(from, described(SHELTER));
    assert.deepEqual(main(from), [0, SHELTER_CODE, "", false]);
    assert.deepEqual(main(from, "--out", to), [0, "", "", true]);
    assert.equal(readFileSync(to, "utf8"), SHELTER_CODE);
  });
});

test("the code of a bundle of no call holds its binding alone", async () => {
  await within(async (directory) => {
    const text = described([]);
    const { binding } = await generated(text, join(directory, "none.ts"));
    assert.deepEqual(binding, {
      ...{ bundle: "web-1.0", edition: "2026-10" },
      pins: { position: 7n, hash: new Uint8Array(32).fill(10) },
    });
    typed(directory, ["none.ts"]);
  });
});
