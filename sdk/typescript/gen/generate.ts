import type { Version } from "../src/bytes.ts";
import { type Bundle, type BundleCall, edition, readBundle } from "../src/edition.ts";
import { DescriptorError } from "../src/errors.ts";
import type { Argument, BaseKind, Ctor, Field, RecordType, SumType, Type } from "../src/types.ts";
import type { Codec } from "../src/value.ts";
import { applied as instance, local, suffix } from "./argument.ts";
import { type Doc, laid, union } from "./layout.ts";
import { Names, camel, identifier, quoted } from "./names.ts";

const HEADER = `// Written by the generator of adtb's TypeScript SDK from the descriptor of a bundle. Do not edit.
`;

/** The host type of each base type, as generated code spells it. */
const BASE: { readonly [K in BaseKind]: string } = {
  I8: "number",
  I16: "number",
  I32: "number",
  I64: "bigint",
  F32: "number",
  F64: "number",
  Text: "string",
  Bytes: "Uint8Array",
  SortKey: "Uint8Array",
  Uuid: "Uint8Array",
  Instant: "adtb.Instant",
  Date: "adtb.CivilDate",
  Time: "adtb.Time",
  DateTime: "adtb.DateTime",
  ZonedDateTime: "adtb.ZonedDateTime",
  Duration: "adtb.Duration",
  Period: "adtb.Period",
};

/** The code of a type: its host type and the host that encodes and decodes it. */
interface Coded {
  readonly type: Doc;
  readonly host: Doc;
  /** Whether `type` needs parentheses before `[]`. */
  readonly loose?: boolean;
}

/** A declared type, applied to its arguments when it takes any. */
interface Named {
  readonly name: string;
  readonly args?: readonly Argument[];
}

/** What the calls reach of one declared type at its arguments, over every place they reach it. */
interface Declared {
  /** The type, of a record or newtype. */
  readonly one: Type | undefined;
  /** Each constructor reached, by name, of a sum of which one has fields. */
  readonly objects: Map<string, Ctor>;
  /** Each constructor reached where no constructor listed has fields. */
  readonly literals: Map<string, Ctor>;
}

/** What the calls reach of the key of one relation. */
interface Relation {
  readonly value: Type;
  readonly ctors: Set<bigint>;
  /** How many constructors each key of it names. */
  readonly named: Set<number>;
}

/** Returns `text` as a message states it. */
const shown = (text: string): string => JSON.stringify(text);
const key = (type: Type | Named): string =>
  JSON.stringify(type, (_, v: unknown) => (typeof v === "bigint" ? String(v) : v));
/** Returns what tells the type `named` from every other: its name and each of its arguments whole. */
const identity = ({ name, args = [] }: Named): string => `type ${key({ name, args })}`;
const byId = (a: bigint, b: bigint): number => (a < b ? -1 : a > b ? 1 : 0);
const byTag = (a: Ctor, b: Ctor): number => byId(a.tag, b.tag);

function braces(items: readonly Doc[], separator: "," | ";"): Doc {
  return { open: "{", items, close: "}", separator };
}

function applied(to: string, args: readonly Doc[], brackets: "()" | "<>" | "[]" = "()"): Doc {
  const [open, close] = [`${to}${brackets.charAt(0)}`, brackets.charAt(1)];
  return { open, items: args, close, separator: "," };
}

/** Returns the type of the values of the sum `name` whose constructors are `ctors`. */
function narrowed(name: string, ctors: readonly Ctor[]): Doc {
  const some = ctors.map((c) => quoted(c.name)).join(" | ");
  return `Extract<${name}, { readonly $ctor: ${some} }>`;
}

/** The items of one generated file, each after those it names. */
class Module {
  readonly #codec: Codec;
  readonly #names = new Names();
  readonly #declared = new Map<string, Declared>();
  readonly #relations = new Map<string, Relation>();
  /** The names of the items written, by the type's `identity` or the relation. */
  readonly #written = new Map<string, string>();
  readonly items: string[] = [];

  constructor(codec: Codec, calls: readonly BundleCall[]) {
    this.#codec = codec;
    for (const call of calls) {
      for (const p of call.params) this.#reach(p.type);
      this.#reach(call.result);
    }
  }

  /** Record what `type` names, refusing two types of one name and the same arguments. */
  #reach(type: Type): void {
    const alike = (a: Type, b: Type, what: string): void => {
      if (key(a) !== key(b)) throw new DescriptorError(`${what} names two types`);
    };
    switch (type.kind) {
      case "set":
        return this.#reach(type.element);
      case "key": {
        const none = { value: type.value, ctors: new Set<bigint>(), named: new Set<number>() };
        const known = this.#relations.get(type.relation) ?? none;
        alike(known.value, type.value, `the key of ${shown(type.relation)}`);
        for (const c of type.ctors) known.ctors.add(c);
        known.named.add(new Set(type.ctors).size);
        this.#relations.set(type.relation, known);
        return this.#reach(type.value);
      }
      case "newtype":
      case "record": {
        if (type.name !== "") {
          const known = this.#type(type, type);
          const what = shown(instance(type.name, type.args));
          alike(known.one ?? type, type, what);
          if (known.objects.size > 0) throw new DescriptorError(`${what} names two types`);
        }
        if (type.kind === "newtype") return this.#reach(type.inner);
        return type.fields.forEach((f) => this.#reach(f.type));
      }
      case "sum": {
        const { form } = this.#codec.form(type);
        if (type.name !== "" && (form === "literals" || form === "objects")) {
          const known = this.#type(type, undefined);
          const what = shown(instance(type.name, type.args));
          for (const c of type.ctors) {
            const tagged = [...known[form].values()].find((other) => other.tag === c.tag);
            const other = known[form].get(c.name) ?? tagged ?? c;
            alike({ ...type, ctors: [other] }, { ...type, ctors: [c] }, what);
            known[form].set(c.name, c);
          }
          if (known.one !== undefined && form === "objects") {
            throw new DescriptorError(`${what} names two types`);
          }
        }
        return type.ctors.forEach((c) => c.fields.forEach((f) => this.#reach(f.type)));
      }
      default:
        return;
    }
  }

  #type(named: Named, one: Type | undefined): Declared {
    const of = identity(named);
    const known = this.#declared.get(of) ?? { one, objects: new Map(), literals: new Map() };
    const all = { ...known, one: known.one ?? one };
    this.#declared.set(of, all);
    return all;
  }

  /** Returns the name of the item of the declared type `named`, as `#item` does. */
  #typed(named: Named, write: (name: string) => void): string {
    const described = `the type ${shown(instance(named.name, named.args))}`;
    const name = (): string => local(named.name, described) + suffix(named.args ?? []);
    return this.#item(identity(named), described, name, write);
  }

  /** Returns the name of the item `what`, taking `named` and writing it with `write` the first time. */
  #item(what: string, described: string, named: () => string, write: (name: string) => void): string {
    const known = this.#written.get(what);
    if (known !== undefined) return known;
    const name = this.#names.take(named(), described);
    this.#written.set(what, name);
    write(name);
    return name;
  }

  /** Returns the code of `type`, `site` the name of an anonymous type there. */
  #coded(type: Type, site: string): Coded {
    switch (type.kind) {
      case "Decimal":
        return { type: "adtb.Decimal", host: `wire.decimal(${type.scale})` };
      case "record": {
        if (this.#codec.nullable(type)) return { type: "null", host: "wire.unit()" };
        const name =
          type.name === ""
            ? this.#record(this.#names.take(site, "an anonymous record"), type)
            : this.#typed(type, (name) => this.#record(name, type));
        return { type: name, host: name };
      }
      case "sum":
        return this.#sum(type, site);
      case "set": {
        const { type: held, host, loose = false } = this.#coded(type.element, site);
        return {
          type: ["readonly ", ...(loose ? ["(", held, ")"] : [held]), "[]"],
          host: applied("wire.set", [host]),
          loose: true,
        };
      }
      case "key":
        return this.#key(type.relation, type.ctors);
      case "newtype": {
        const name = this.#typed(type, (name) => {
          const inner = this.#coded(type.inner, `${name}Value`);
          const text = quoted(type.name);
          const mark = quoted(instance(type.name, type.args));
          const host = applied("wire.newtype", [text, inner.host, ...(mark === text ? [] : [mark])]);
          const marked = applied("adtb.Newtype", [mark, inner.type], "<>");
          this.#pair(name, marked, [`export const ${name} = `, host, ";"]);
        });
        return { type: name, host: name };
      }
      default:
        return { type: BASE[type.kind], host: `wire.base(${quoted(type.kind)})` };
    }
  }

  /** Write the type `declared` as `type` and the statement `host`. */
  #pair(declared: string, type: Doc, host: Doc): void {
    this.items.push(`${laid([`export type ${declared} = `, type, ";"])}\n${laid(host)}\n`);
  }

  /** Returns the types and the hosts of `fields` of the item `owner`, each keyed by its name. */
  #fields(owner: string, fields: readonly Field[]): { readonly types: Doc[]; readonly hosts: Doc } {
    const types: Doc[] = [];
    const hosts: Doc[] = [];
    for (const f of fields) {
      identifier(f.name, "the field");
      const { type, host } = this.#coded(f.type, owner + camel(f.name));
      types.push([`readonly ${f.name}: `, type]);
      hosts.push([`${f.name}: `, host]);
    }
    return { types, hosts: braces(hosts, ",") };
  }

  #record(name: string, type: RecordType): string {
    const { types, hosts } = this.#fields(name, type.fields);
    const members = types.map((t) => `  ${laid(t, 2, 2, [";"])};\n`).join("");
    const host = applied(`wire.record<${name}>`, [quoted(type.name), hosts]);
    this.items.push(
      `export interface ${name} {\n${members}}\n${laid([`export const ${name} = `, host, ";"])}\n`,
    );
    return name;
  }

  #sum(type: SumType, site: string): Coded {
    const as = this.#codec.form(type);
    const [first] = type.ctors;
    const only = type.ctors.length === 1 && first !== undefined ? [quoted(first.name)] : [];
    switch (as.form) {
      case "bool":
        return { type: "boolean", host: applied("wire.bool", only) };
      case "option": {
        if (as.held === undefined) return { type: "null", host: "wire.none()" };
        const held = this.#coded(as.held, site);
        const some = this.#codec.nullable(as.held) ? applied("adtb.Some", [held.type], "<>") : held.type;
        return { type: [some, " | null"], host: applied("wire.option", [held.host, ...only]), loose: true };
      }
      case "literals":
        return this.#literals(type, site);
      case "objects": {
        if (type.name === "") {
          const name = this.#names.take(site, "an anonymous sum");
          this.#objects(name, type);
          return { type: name, host: name };
        }
        const ctors = [...(this.#declared.get(identity(type))?.objects.values() ?? [])].sort(byTag);
        const name = this.#typed(type, (name) => this.#objects(name, { ...type, ctors }));
        if (ctors.length === type.ctors.length) return { type: name, host: name };
        const names = type.ctors.map((c) => quoted(c.name));
        return { type: narrowed(name, type.ctors), host: applied(`${name}.only`, names) };
      }
    }
  }

  /** Returns the code of a sum of nullary constructors. */
  #literals(type: SumType, site: string): Coded {
    const written = (ctors: readonly Ctor[]): { readonly names: string[]; readonly host: Doc } => {
      const tags = ctors.map((c) => `${identifier(c.name, "the constructor")}: ${c.tag}n`);
      return {
        names: ctors.map((c) => quoted(c.name)),
        host: [quoted(type.name), ", ", braces(tags, ",")],
      };
    };
    const own = written(type.ctors);
    const loose = own.names.length > 1;
    const known = this.#declared.get(identity(type));
    if (known !== undefined && (known.one !== undefined || known.objects.size > 0)) {
      const some = own.names.join(" | ");
      return { type: some, host: [`wire.literals<${some}>(`, own.host, ")"], loose };
    }
    const write = (name: string, ctors: readonly Ctor[]): void => {
      const { names, host } = written(ctors);
      const text = laid([`export const ${name} = wire.literals<${name}>(`, host, ");"]);
      this.items.push(`${union(name, names)}\n${text}\n`);
    };
    if (type.name === "") {
      const name = this.#names.take(site, "an anonymous sum");
      write(name, type.ctors);
      return { type: name, host: name };
    }
    const ctors = [...(known?.literals.values() ?? [])].sort(byTag);
    const name = this.#typed(type, (name) => write(name, ctors));
    if (ctors.length === type.ctors.length) return { type: name, host: name };
    return { type: own.names.join(" | "), host: applied(`${name}.only`, own.names), loose };
  }

  /** Write the item `name` of a sum of which a constructor has fields. */
  #objects(name: string, type: SumType): void {
    const members: Doc[] = [];
    const hosts: Doc[] = [];
    for (const c of type.ctors) {
      identifier(c.name, "the constructor");
      const { types, hosts: held } = this.#fields(name + c.name, c.fields);
      members.push(braces([`readonly $ctor: ${quoted(c.name)}`, ...types], ";"));
      hosts.push([`${c.name}: `, applied("", [`${c.tag}n`, held], "[]")]);
    }
    const host = applied(`wire.sum<${name}>`, [quoted(type.name), braces(hosts, ",")]);
    this.items.push(`${union(name, members)}\n${laid([`export const ${name} = `, host, ";"])}\n`);
  }

  /** Returns the code of a key of `relation` naming the constructors `ctors`. */
  #key(relation: string, ctors: readonly bigint[]): Coded {
    const known = this.#relations.get(relation);
    if (known === undefined) throw new Error(`the relation ${relation} is not reached`);
    const ids = (some: Iterable<bigint>): string[] => [...some].sort(byId).map((c) => `${c}n`);
    const own = ids(new Set(ctors));
    const every = ids(known.ctors);
    const described = `the key of ${shown(relation)}`;
    const base = (): string => `${camel(local(relation, described))}Key`;
    const name = this.#item(`key of ${relation}`, described, base, (name) => {
      const value = this.#coded(known.value, `${name}Value`);
      const all = every.join(" | ") || "never";
      const apart = known.named.size > 1 || !known.named.has(every.length);
      const type = [quoted(relation), apart ? "Ctors" : all, value.type];
      const host = [quoted(relation), applied("", every, "[]"), value.host];
      this.#pair(
        apart ? `${name}<Ctors extends ${all} = ${all}>` : name,
        applied("adtb.Key", type, "<>"),
        [`export const ${name} = `, applied("wire.key", host), ";"],
      );
    });
    if (own.length === every.length) return { type: name, host: name };
    return { type: `${name}<${own.join(" | ") || "never"}>`, host: applied(`${name}.only`, own) };
  }

  /** Write the callable of `call`. */
  call(call: BundleCall): void {
    const name = this.#names.take(call.name, `the ${call.kind} ${shown(call.name)}`);
    const types: Doc[] = [];
    const hosts: Doc[] = [];
    const params = new Set<string>();
    for (const p of call.params) {
      identifier(p.name, `the parameter of ${name}`);
      if (params.has(p.name)) throw new DescriptorError(`${name} has two parameters ${p.name}`);
      params.add(p.name);
      const { type, host } = this.#coded(p.type, `${camel(name)}${camel(p.name)}Arg`);
      types.push([`readonly ${p.name}: `, type]);
      hosts.push([`${p.name}: `, host]);
    }
    const result = this.#coded(call.result, camel(name) + (call.result.kind === "set" ? "Row" : "Value"));
    const none = params.size === 0;
    const as = applied("adtb.Callable", [none ? "null" : braces(types, ";"), result.type], "<>");
    const args = none ? "null" : braces(hosts, ",");
    const made = applied("wire.call", [quoted(call.kind), String(call.ordinal), args, result.host]);
    this.items.push(`${laid([`export const ${name}: `, as, " = ", made, ";"])}\n`);
  }
}

/** Returns the code of `version`. */
function pinned(version: Version): Doc {
  const digits = Buffer.from(version.hash).toString("hex");
  return applied("adtb.version", [`${version.position}n`, quoted(digits)]);
}

/**
 * Returns the TypeScript source of the calls of the bundle the descriptor `text` states, `sdk` the
 * specifier it imports the SDK by. It holds the bundle's binding, then each call in ordinal order,
 * after the types it is the first to reach, each type after those it names. Throws a
 * DescriptorError when it generates none.
 */
export function generate(text: string, sdk = "adtb"): string {
  const bundle: Bundle = readBundle(text);
  const codec = edition(bundle.edition)?.codec;
  if (codec === undefined) {
    throw new DescriptorError(`this SDK does not implement the edition ${shown(bundle.edition)}`);
  }
  const module = new Module(codec, bundle.calls);
  for (const call of bundle.calls) module.call(call);
  const { catalog } = bundle;
  const members: Doc[] = [
    `bundle: ${quoted(bundle.name)}`,
    ["pins: ", pinned(bundle.pins)],
    ...(catalog === undefined ? [] : [["catalog: ", pinned(catalog)]]),
    `edition: ${quoted(bundle.edition)}`,
  ];
  const binding = `${laid(["export const BINDING: adtb.Binding = ", braces(members, ","), ";"])}\n`;
  const wire = bundle.calls.length === 0 ? [] : ["const wire = new adtb.Wire(BINDING);\n"];
  const imported = `import * as adtb from ${JSON.stringify(sdk)};\n`;
  return [HEADER + "\n" + imported, binding, ...wire, ...module.items].join("\n");
}
