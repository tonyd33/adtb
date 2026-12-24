"""The types values are encoded at, their descriptors on the wire and their JSON form."""

import enum
import re
from collections.abc import Sequence
from dataclasses import dataclass
from typing import Any

from .errors import DescriptorError, EncodeError, MalformedError
from .wire import Reader, Writer

DEPTH = 256
"""The deepest a type nests, the outermost at level 1."""


class _Head(enum.IntEnum):
    """The first byte of the descriptor of each other type."""

    DECIMAL = 0x07
    RECORD = 0x20
    SUM = 0x21
    SET = 0x22
    KEY = 0x23
    NEWTYPE = 0x24


class Base(enum.Enum):
    """A type whose descriptor is one byte, the member's value."""

    I8 = 0x01
    I16 = 0x02
    I32 = 0x03
    I64 = 0x04
    F32 = 0x05
    F64 = 0x06
    Text = 0x08
    Bytes = 0x09
    Instant = 0x0A
    Date = 0x0B
    Time = 0x0C
    DateTime = 0x0D
    ZonedDateTime = 0x0E
    Duration = 0x0F
    Period = 0x10
    SortKey = 0x11
    Uuid = 0x12


_BASES = {base.value: base for base in Base}


@dataclass(frozen=True, slots=True)
class DecimalType:
    scale: int


@dataclass(frozen=True, slots=True)
class Field:
    name: str
    type: "Type"


@dataclass(frozen=True, slots=True)
class Argument:
    """
    A type a declared type is applied to: which type it is, and never what it holds. `kind` is as a
    descriptor names it. `name` is a declared type's or a key's relation, `ctors` the constructors
    of it alone when not every one is meant, and `args` the arguments of a declared type or the one
    type a set or a tag is of. `cases` holds the id, name and fields of each constructor of an
    anonymous sum, and one with the fields of an anonymous record.
    """

    kind: str
    scale: int = 0
    name: str = ""
    ctors: tuple[str, ...] | None = None
    args: "tuple[Argument, ...]" = ()
    cases: "tuple[tuple[int, str, tuple[tuple[str, Argument], ...]], ...]" = ()


@dataclass(frozen=True, slots=True)
class RecordType:
    """
    A record, `name` empty for an anonymous one. `args` are the arguments of a declared type that a
    descriptor states, as in the types below. A server states none.
    """

    name: str
    fields: tuple[Field, ...]
    args: tuple[Argument, ...] = ()


@dataclass(frozen=True, slots=True)
class Ctor:
    tag: int
    name: str
    fields: tuple[Field, ...] = ()


@dataclass(frozen=True, slots=True)
class SumType:
    """A sum, `name` empty for an anonymous one."""

    name: str
    ctors: tuple[Ctor, ...]
    args: tuple[Argument, ...] = ()


@dataclass(frozen=True, slots=True)
class SetType:
    element: "Type"


@dataclass(frozen=True, slots=True)
class KeyType:
    relation: str
    ctors: tuple[int, ...]
    value: "Type"


@dataclass(frozen=True, slots=True)
class NewtypeType:
    name: str
    inner: "Type"
    args: tuple[Argument, ...] = ()


type Type = Base | DecimalType | RecordType | SumType | SetType | KeyType | NewtypeType


def _repeated(named: Sequence[Field | Ctor]) -> bool:
    return len({n.name for n in named}) != len(named)


def _unsound(type: RecordType | SumType) -> str | None:
    """Returns why the fields or constructors of `type` are not those of a type, if they are not."""
    ctors = type.ctors if isinstance(type, SumType) else (type,)
    if any(_repeated(c.fields) for c in ctors):
        return "two fields have one name"
    if isinstance(type, SumType):
        if not type.ctors:
            return "a sum lists no constructor"
        if len({c.tag for c in type.ctors}) != len(type.ctors) or _repeated(type.ctors):
            return "a sum lists one constructor twice"
    return None


# The functions below take one frame of Python's stack for each level a type nests: a helper between
# them and their own recursion would take the interpreter's limit within the depth allowed.


def read_type(r: Reader, depth: int = 1) -> Type:
    """Returns the type the descriptor `r` holds next describes."""
    if depth > DEPTH:
        raise MalformedError(f"a type nests deeper than {DEPTH} levels")
    below = depth + 1
    code = r.unsigned(1)
    if (base := _BASES.get(code)) is not None:
        return base
    made: RecordType | SumType
    match code:
        case _Head.DECIMAL:
            scale = r.uvarint()
            if scale > 255:
                raise MalformedError("a decimal's scale is past 255")
            return DecimalType(scale)
        case _Head.RECORD:
            name = r.text()
            fields = [Field(r.text(), read_type(r, below)) for _ in range(r.count())]
            made = RecordType(name, tuple(fields))
        case _Head.SUM:
            name = r.text()
            ctors: list[Ctor] = []
            for _ in range(r.count()):
                tag, ctor = r.uvarint(), r.text()
                fields = [Field(r.text(), read_type(r, below)) for _ in range(r.count())]
                ctors.append(Ctor(tag, ctor, tuple(fields)))
            made = SumType(name, tuple(ctors))
        case _Head.SET:
            return SetType(read_type(r, below))
        case _Head.KEY:
            relation = r.text()
            ids = [r.uvarint() for _ in range(r.count())]
            return KeyType(relation, tuple(ids), read_type(r, below))
        case _Head.NEWTYPE:
            return NewtypeType(r.text(), read_type(r, below))
        case _:
            raise MalformedError("a type descriptor starts with a byte no type has")
    if why := _unsound(made):
        raise MalformedError(why)
    return made


def write_type(w: Writer, type: Type, depth: int = 1) -> None:
    """Append the descriptor of `type`."""
    if depth > DEPTH:
        raise EncodeError(f"a type nests deeper than {DEPTH} levels")
    match type:
        case Base():
            w.unsigned(type.value, 1)
        case DecimalType(scale):
            w.unsigned(_Head.DECIMAL, 1)
            w.uvarint(scale)
        case RecordType(name) | SumType(name):
            w.unsigned(_Head.RECORD if isinstance(type, RecordType) else _Head.SUM, 1)
            w.text(name)
            if isinstance(type, SumType):
                w.uvarint(len(type.ctors))
            for ctor in type.ctors if isinstance(type, SumType) else (type,):
                if isinstance(ctor, Ctor):
                    w.uvarint(ctor.tag)
                    w.text(ctor.name)
                w.uvarint(len(ctor.fields))
                for field in ctor.fields:
                    w.text(field.name)
                    write_type(w, field.type, depth + 1)
        case SetType(element):
            w.unsigned(_Head.SET, 1)
            write_type(w, element, depth + 1)
        case KeyType(relation, ids, value):
            w.unsigned(_Head.KEY, 1)
            w.text(relation)
            w.uvarint(len(ids))
            for id in ids:
                w.uvarint(id)
            write_type(w, value, depth + 1)
        case NewtypeType(name, inner):
            w.unsigned(_Head.NEWTYPE, 1)
            w.text(name)
            write_type(w, inner, depth + 1)
        case _:
            raise EncodeError("the type is no Type")


def members(json: object, what: str, *keys: str) -> dict[str, Any]:
    """Returns the members of the JSON object `json`, refusing one whose keys are not `keys`."""
    if not isinstance(json, dict) or json.keys() != set(keys):
        raise DescriptorError(f"{what} is no object of the keys {', '.join(keys)} alone")
    return json


def text_of(json: object, what: str) -> str:
    if not isinstance(json, str):
        raise DescriptorError(f"{what} is no string")
    return json


def decimal_of(json: object, what: str) -> int:
    """Returns the integer the decimal string `json` spells."""
    if not isinstance(json, str) or not re.fullmatch("0|[1-9][0-9]{0,19}", json):
        raise DescriptorError(f"{what} is no decimal string")
    return int(json)


def array_of(json: object, what: str) -> list[object]:
    if not isinstance(json, list):
        raise DescriptorError(f"{what} is no array")
    return json


_ARGUMENTS = {
    **{base: () for base in Base.__members__},
    "Decimal": ("scale",),
    "record": ("fields",),
    "sum": ("ctors",),
    "set": ("element",),
    "key": ("relation", "ctors"),
    "tag": ("of",),
    "declared": ("name", "args", "ctors"),
}
"""The members beside `kind` of each kind of type argument."""


def _scale_of(json: object) -> int:
    if type(json) is not int or not 0 <= json <= 255:
        raise DescriptorError("a decimal's scale is no integer from 0 to 255")
    return json


def argument_of(json: object, depth: int) -> Argument:
    """Returns the type argument the JSON form `json` of a descriptor states."""
    if depth > DEPTH:
        raise DescriptorError(f"a type nests deeper than {DEPTH} levels")
    kind = json.get("kind") if isinstance(json, dict) else None
    if not isinstance(kind, str) or kind not in _ARGUMENTS:
        raise DescriptorError("a type argument is of no kind this client knows")
    held = members(json, "a type argument", "kind", *_ARGUMENTS[kind])
    below = depth + 1
    match kind:
        case "Decimal":
            return Argument(kind, scale=_scale_of(held["scale"]))
        case "record" | "sum":
            parts = [{"tag": "0", "name": "", "fields": held.get("fields")}]
            if kind == "sum":
                parts = [
                    members(each, "a constructor", "tag", "name", "fields")
                    for each in array_of(held["ctors"], "ctors")
                ]
            cases = []
            for part in parts:
                fields = [
                    (text_of(f["name"], "a name"), argument_of(f["type"], below))
                    for each in array_of(part["fields"], "fields")
                    for f in [members(each, "a field", "name", "type")]
                ]
                tag = decimal_of(part["tag"], "a tag")
                cases.append((tag, text_of(part["name"], "a name"), tuple(fields)))
            return Argument(kind, cases=tuple(cases))
        case "set" | "tag":
            of = held["element" if kind == "set" else "of"]
            return Argument(kind, args=(argument_of(of, below),))
        case "key" | "declared":
            name = text_of(held["relation" if kind == "key" else "name"], "a name")
            ctors = None
            if held["ctors"] is not None:
                every = array_of(held["ctors"], "ctors")
                ctors = tuple(text_of(c, "a constructor's name") for c in every)
            applied = array_of(held["args"], "args") if kind == "declared" else []
            args = tuple([argument_of(each, below) for each in applied])
            return Argument(kind, name=name, ctors=ctors, args=args)
        case _:
            return Argument(kind)


def type_of_json(json: object, depth: int = 1) -> Type:
    """Returns the type the JSON form `json` of a descriptor describes."""
    if depth > DEPTH:
        raise DescriptorError(f"a type nests deeper than {DEPTH} levels")
    below = depth + 1
    kind = json.get("kind") if isinstance(json, dict) else None
    if isinstance(kind, str) and kind in Base.__members__:
        members(json, "a base type", "kind")
        return Base[kind]
    made: RecordType | SumType
    match kind:
        case "Decimal":
            return DecimalType(_scale_of(members(json, "a decimal", "kind", "scale")["scale"]))
        case "record" | "sum":
            held_in = "ctors" if kind == "sum" else "fields"
            top = members(json, f"a {kind}", "kind", "name", "args", held_in)
            args = tuple([argument_of(each, below) for each in array_of(top["args"], "args")])
            parts = [top]
            if kind == "sum":
                held = array_of(top["ctors"], "ctors")
                parts = [members(c, "a constructor", "tag", "name", "fields") for c in held]
            ctors: list[Ctor] = []
            for part in parts:
                fields = [
                    Field(text_of(f["name"], "a name"), type_of_json(f["type"], below))
                    for each in array_of(part["fields"], "fields")
                    for f in [members(each, "a field", "name", "type")]
                ]
                tag = decimal_of(part["tag"], "a tag") if kind == "sum" else 0
                ctors.append(Ctor(tag, text_of(part["name"], "a name"), tuple(fields)))
            if kind == "sum":
                made = SumType(text_of(top["name"], "a name"), tuple(ctors), args)
            else:
                made = RecordType(ctors[0].name, ctors[0].fields, args)
        case "set":
            element = members(json, "a set", "kind", "element")["element"]
            return SetType(type_of_json(element, below))
        case "key":
            key = members(json, "a key", "kind", "relation", "ctors", "value")
            ids = [decimal_of(c, "a constructor id") for c in array_of(key["ctors"], "ctors")]
            relation = text_of(key["relation"], "a relation")
            return KeyType(relation, tuple(ids), type_of_json(key["value"], below))
        case "newtype":
            new = members(json, "a newtype", "kind", "name", "args", "inner")
            args = tuple([argument_of(each, below) for each in array_of(new["args"], "args")])
            inner = type_of_json(new["inner"], below)
            return NewtypeType(text_of(new["name"], "a name"), inner, args)
        case _:
            raise DescriptorError("a type is of no kind this client knows")
    if why := _unsound(made):
        raise DescriptorError(why)
    return made
