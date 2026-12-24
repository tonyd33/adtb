import type { Argument } from "../src/types.ts";
import { DescriptorError } from "../src/errors.ts";
import { camel } from "./names.ts";

/** Returns NAME of the name `qualified`, `MODULE::NAME`. */
export function local(qualified: string, what: string): string {
  const [, name] = /^[a-z][A-Za-z0-9_]*::([A-Za-z][A-Za-z0-9_]*)$/.exec(qualified) ?? [];
  if (name === undefined) throw new DescriptorError(`${what} is not named MODULE::NAME`);
  return name;
}

/** Returns what the name of a declared type applied to `args` ends with: the name of each in turn. */
export function suffix(args: readonly Argument[]): string {
  return args.map(nameOf).join("");
}

function nameOf(arg: Argument): string {
  switch (arg.kind) {
    case "Decimal":
      return `Decimal${arg.scale}`;
    case "record":
      return arg.fields.length === 0 ? "Unit" : arg.fields.map((f) => camel(f.name)).join("");
    case "sum":
      return arg.ctors.map((c) => c.name).join("");
    case "set":
      return `Set${nameOf(arg.element)}`;
    case "key":
      return [camel(local(arg.relation, "a relation")), "Key", ...(arg.ctors ?? [])].join("");
    case "tag":
      return `Tag${nameOf(arg.of)}`;
    case "declared":
      return [local(arg.name, "a type argument"), suffix(arg.args), ...(arg.ctors ?? [])].join("");
    default:
      return arg.kind;
  }
}

/** Returns the declared type `name` applied to `args`, as the schema language writes it. */
export function applied(name: string, args: readonly Argument[] = []): string {
  const spelled = args.map((arg) => {
    const text = written(arg);
    return text.includes(" ") ? `(${text})` : text;
  });
  return [name, ...spelled].join(" ");
}

function written(arg: Argument): string {
  const fields = (all: readonly { readonly name: string; readonly type: Argument }[]): string =>
    all.length === 0 ? "" : ` { ${all.map((f) => `${f.name}: ${written(f.type)}`).join(", ")} }`;
  const of = (name: string, ctors: readonly string[] | null): string => {
    if (ctors === null) return name;
    return ctors.length === 1 ? `${name}.${ctors[0]}` : `${name}.(${ctors.join(" | ")})`;
  };
  switch (arg.kind) {
    case "Decimal":
      return `Decimal ${arg.scale}`;
    case "record":
      return arg.fields.length === 0 ? "()" : fields(arg.fields).trimStart();
    case "sum":
      return arg.ctors.map((c) => c.name + fields(c.fields)).join(" | ");
    case "set":
      return applied("Set", [arg.element]);
    case "key":
      return `Key ${of(arg.relation, arg.ctors)}`;
    case "tag":
      return applied("Tag", [arg.of]);
    case "declared":
      return applied(of(arg.name, arg.ctors), arg.args);
    default:
      return arg.kind;
  }
}
