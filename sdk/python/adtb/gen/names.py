import json
import keyword
import re

from ..wiretype import Argument


class RefusedError(Exception):
    """The generator writes no code for a descriptor, for what the text says of the item named."""


BUILTINS = frozenset(["bool", "bytes", "float", "int", "list", "str"])
"""The builtin types host types are made of. A class with a field of such a name hides the type."""

USED = BUILTINS | {
    *["adtb", "builtins", "dataclass", "enum"],
    *["BINDING", "Decimal", "Literal", "NewType"],
}
"""The names generated code uses beside those of its own items."""


def written(name: str) -> str:
    """
    Returns `name` as code or a comment holds it, refusing one with a character that no name of a
    descriptor has and that could end the text it is written into.
    """
    if not re.fullmatch("[A-Za-z0-9_:.-]*", name):
        raise RefusedError(f"the name {json.dumps(name)} is no name of a descriptor")
    return name


def local(qualified: str, what: str) -> str:
    """Returns NAME of the name `qualified`, `MODULE::NAME`, which `what` has."""
    found = re.fullmatch("[a-z][A-Za-z0-9_]*::([A-Za-z][A-Za-z0-9_]*)", qualified)
    if found is None:
        raise RefusedError(f"{what} is not named MODULE::NAME")
    return found[1]


def camel(name: str) -> str:
    """Returns `name` in upper camel case: each part between underscores capitalised."""
    return "".join(part[:1].upper() + part[1:] for part in name.split("_"))


def spelled(name: str, what: str, *, upper: bool = False) -> str:
    """
    Returns `name`, refusing one that `what` cannot have in Python. A type or a constructor begins
    with an `upper` case letter in the schema language and any other name with a lower case one.
    """
    if not re.fullmatch(("[A-Z]" if upper else "[a-z]") + "[A-Za-z0-9_]*", name):
        why = "which the schema language does not allow"
        raise RefusedError(f'{what} has the name "{name}", {why}')
    if keyword.iskeyword(name):
        raise RefusedError(f"{what} takes the name {name}, which Python reserves")
    return name


class Names:
    """The names of the items of one module, each taken once."""

    def __init__(self) -> None:
        self._taken: dict[str, str] = {}

    def take(self, name: str, what: str, *, upper: bool = True) -> str:
        """Take `name` for the item `what`, refusing one that it cannot have or another item has."""
        spelled(name, what, upper=upper)
        if name in USED:
            raise RefusedError(f"{what} takes the name {name}, which generated code uses")
        if name in self._taken:
            raise RefusedError(f"{self._taken[name]} and {what} both take the name {name}")
        self._taken[name] = what
        return name


def name_of(arg: Argument) -> str:
    """Returns what `arg` adds to the name of a type applied to it."""
    match arg.kind:
        case "Decimal":
            return f"Decimal{arg.scale}"
        case "record":
            ((_, _, fields),) = arg.cases
            return "".join(camel(name) for name, _ in fields) or "Unit"
        case "sum":
            return "".join(name for _, name, _ in arg.cases)
        case "set" | "tag":
            return arg.kind.capitalize() + names_of(arg.args)
        case "key":
            return "".join([camel(local(arg.name, "a relation")), "Key", *(arg.ctors or ())])
        case "declared":
            name = local(arg.name, "a type argument")
            return "".join([name, names_of(arg.args), *(arg.ctors or ())])
        case base:
            return base


def names_of(args: tuple[Argument, ...]) -> str:
    return "".join(map(name_of, args))


def applied(name: str, args: tuple[Argument, ...]) -> str:
    """Returns the type `name` applied to `args` as the schema language writes it."""
    texts = map(_written, args)
    return " ".join([name, *(f"({text})" if " " in text else text for text in texts)])


def _written(arg: Argument) -> str:
    def fields(held: tuple[tuple[str, Argument], ...]) -> str:
        return "{ " + ", ".join(f"{name}: {_written(type)}" for name, type in held) + " }"

    of = arg.name
    if arg.ctors is not None:
        of += f".{arg.ctors[0]}" if len(arg.ctors) == 1 else f".({' | '.join(arg.ctors)})"
    match arg.kind:
        case "Decimal":
            return f"Decimal {arg.scale}"
        case "record":
            ((_, _, held),) = arg.cases
            return fields(held) if held else "()"
        case "sum":
            cases = (f"{name} {fields(held)}" if held else name for _, name, held in arg.cases)
            return " | ".join(cases)
        case "set" | "tag":
            return applied(arg.kind.capitalize(), arg.args)
        case "key":
            return f"Key {of}"
        case "declared":
            return applied(of, arg.args)
        case base:
            return base
