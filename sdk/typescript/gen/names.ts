import { DescriptorError } from "../src/errors.ts";

/** The words no item of a module can take as its name. */
export const RESERVED: readonly string[] = [
  ...["arguments", "await", "break", "case", "catch", "class", "const", "continue", "debugger"],
  ...["default", "delete", "do", "else", "enum", "eval", "export", "extends", "false", "finally"],
  ...["for", "function", "if", "implements", "import", "in", "instanceof", "interface", "let", "new"],
  ...["null", "package", "private", "protected", "public", "return", "static", "super", "switch"],
  ...["this", "throw", "true", "try", "typeof", "undefined", "var", "void", "while", "with", "yield"],
  // An import of a module that exports it waits for what it answers.
  "then",
];

/** The names generated code gives its own items or takes from the language. */
export const TAKEN: readonly string[] = ["BINDING", "Extract", "Uint8Array", "adtb", "wire"];

/** Returns `name`, refusing one that is no identifier of a schema. `what` says whose it is. */
export function identifier(name: string, what: string): string {
  if (!/^[A-Za-z][A-Za-z0-9_]*$/.test(name)) {
    throw new DescriptorError(`${what} ${JSON.stringify(name)} is no identifier`);
  }
  return name;
}

/**
 * Returns `name` as code states it, a string, refusing one with a character that no name of a
 * descriptor has: a type applied to its arguments has the punctuation of the schema language too.
 */
export function quoted(name: string): string {
  if (!/^[A-Za-z0-9_:.\- ,|(){}]*$/.test(name)) {
    throw new DescriptorError(`the name ${JSON.stringify(name)} is no name of a descriptor`);
  }
  return `"${name}"`;
}

/** Returns `name` in upper camel case: each part between underscores capitalised. */
export function camel(name: string): string {
  return name
    .split("_")
    .map((part) => part.charAt(0).toUpperCase() + part.slice(1))
    .join("");
}

/** The names of the items of one module, each taken once. */
export class Names {
  readonly #taken = new Map<string, string>();

  /** Take `name` for the item `what`, refusing one that is no name or that another item has. */
  take(name: string, what: string): string {
    identifier(name, `the name of ${what}`);
    if (RESERVED.includes(name)) {
      throw new DescriptorError(`${what} takes the name ${name}, which TypeScript reserves`);
    }
    if (TAKEN.includes(name)) {
      throw new DescriptorError(`${what} takes the name ${name}, which generated code uses`);
    }
    const other = this.#taken.get(name);
    if (other !== undefined) {
      throw new DescriptorError(`${other} and ${what} both take the name ${name}`);
    }
    this.#taken.set(name, what);
    return name;
  }
}
