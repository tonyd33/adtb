from collections.abc import Sequence
from dataclasses import dataclass

WIDTH = 100
"""The most columns of a line, where a list can break to keep within them."""


@dataclass(frozen=True, slots=True)
class Group:
    """
    Items between brackets, on one line or, where they do not fit, each on a line of its own. The
    text `between` parts two of them, before the second of two lines when it is ` | `.
    """

    open: str
    items: Sequence["Doc"]
    close: str
    between: str = ", "


type Doc = str | Group | Sequence["Doc"]
"""Code to lay out once its place is known: a text, a group, or one after another."""


def flat(doc: Doc) -> str:
    match doc:
        case str():
            return doc
        case Group(open, items, close, between):
            return open + between.join(map(flat, items)) + close
        case _:
            return "".join(map(flat, doc))


def _breaks(doc: Doc) -> bool:
    return isinstance(doc, Group) or (not isinstance(doc, str) and any(map(_breaks, doc)))


def laid(doc: Doc, indent: int = 0, after: int = 0) -> str:
    """
    Returns `doc` as code of a line indented by `indent`, `after` the columns that follow it there.
    """
    one = flat(doc)
    if indent + len(one) + after <= WIDTH or not _breaks(doc):
        return one
    if isinstance(doc, Group):
        if not doc.items:
            return one
        pad = " " * (indent + 4)
        if doc.between == " | ":
            lines = [
                f"{pad}{'| ' if i else ''}{laid(item, indent + 4, 2)}\n"
                for i, item in enumerate(doc.items)
            ]
        else:
            # A comma after the one index of a subscript would make a tuple of it.
            ends = ["," for _ in doc.items[1:]] + ["" if doc.close == "]" else ","]
            lines = [
                f"{pad}{laid(item, indent + 4, 1)}{end}\n"
                for item, end in zip(doc.items, ends, strict=True)
            ]
        return f"{doc.open}\n{''.join(lines)}{' ' * indent}{doc.close}"
    # The last group of the line breaks, and those before it only when that is not enough.
    parts = [doc] if isinstance(doc, str) else list(doc)
    last = max(i for i, part in enumerate(parts) if _breaks(part))
    head, tail = parts[:last], parts[last + 1 :]
    broken = laid(parts[last], indent, WIDTH)
    first = flat(head) + broken.partition("\n")[0]
    if indent + len(first) > WIDTH and any(map(_breaks, head)):
        return laid(head, indent, WIDTH) + laid(parts[last], indent, len(flat(tail))) + flat(tail)
    return flat(head) + broken + flat(tail)
