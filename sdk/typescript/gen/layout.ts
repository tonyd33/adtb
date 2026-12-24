/** The most columns of a line, where a list can break to keep within them. */
const WIDTH = 100;

/** Items on one line, or each on a line of its own where they do not fit. */
export interface List {
  readonly open: string;
  readonly items: readonly Doc[];
  readonly close: string;
  /** Ends an item before the next. */
  readonly separator: "," | ";";
}

/** Code laid out once its place is known. */
export type Doc = string | List | readonly Doc[];

function isParts(doc: Doc): doc is readonly Doc[] {
  return Array.isArray(doc);
}

function isList(doc: Doc | undefined): doc is List {
  return doc !== undefined && typeof doc !== "string" && !isParts(doc);
}

function flat(doc: Doc): string {
  if (typeof doc === "string") return doc;
  if (isParts(doc)) return doc.map(flat).join("");
  if (doc.items.length === 0) return doc.open + doc.close;
  const pad = doc.open.endsWith("{") ? " " : "";
  return doc.open + pad + doc.items.map(flat).join(`${doc.separator} `) + pad + doc.close;
}

/** Returns the width of `rest` up to where its first list can break. */
function lead(rest: readonly Doc[]): number {
  let width = 0;
  for (const doc of rest) {
    if (typeof doc === "string") width += doc.length;
    else if (isParts(doc)) return width + lead(doc);
    else return width + doc.open.length;
  }
  return width;
}

/** Returns `doc` as code that starts at `column` of a line indented by `indent`. */
export function laid(doc: Doc, indent = 0, column = indent, after: readonly Doc[] = []): string {
  if (typeof doc === "string") return doc;
  if (isParts(doc)) {
    let out = "";
    doc.forEach((part, i) => {
      const line = out.lastIndexOf("\n");
      const at = line < 0 ? column + out.length : out.length - line - 1;
      out += laid(part, indent, at, [...doc.slice(i + 1), ...after]);
    });
    return out;
  }
  const one = flat(doc);
  if (doc.items.length === 0 || column + one.length + lead(after) <= WIDTH) return one;
  // The braces that end a list of arguments break in place of the list.
  const last = doc.items.at(-1);
  if (doc.close === ")" && isList(last) && last.open === "{" && last.items.length > 0) {
    const before = [doc.open, ...doc.items.slice(0, -1).map((item) => `${flat(item)}, `)].join("");
    if (column + before.length + 1 <= WIDTH) {
      return before + laid(last, indent, WIDTH) + doc.close;
    }
  }
  const pad = " ".repeat(indent);
  const lines = doc.items.map((item, i) => {
    // A list of type arguments takes no comma after its last.
    const end = doc.close === ">" && i === doc.items.length - 1 ? "" : doc.separator;
    return `${pad}  ${laid(item, indent + 2, indent + 2, [end])}${end}\n`;
  });
  return `${doc.open}\n${lines.join("")}${pad}${doc.close}`;
}

/** Returns the statement that declares the type `name` as the union of `members`. */
export function union(name: string, members: readonly Doc[]): string {
  const one = `export type ${name} = ${members.map(flat).join(" | ")};`;
  if (one.length <= WIDTH) return one;
  return `export type ${name} =${members.map((m) => `\n  | ${laid(m, 4, 4, [";"])}`).join("")};`;
}
