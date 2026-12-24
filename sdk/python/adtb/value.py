import decimal
import enum
import math
import re
import struct
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from functools import partial
from typing import Any, Literal, cast

from .errors import DescriptorError, EncodeError, MalformedError
from .temporal import Date, DateTime, Duration, Instant, Period, Time, ZonedDateTime
from .wire import Reader, Writer, integer
from .wiretype import (
    Base,
    Ctor,
    DecimalType,
    KeyType,
    NewtypeType,
    RecordType,
    SetType,
    SumType,
    Type,
)


@dataclass(frozen=True, slots=True)
class Some[T]:
    """A present value of an `Option` whose own value may be `None`."""

    value: T


@dataclass(frozen=True, slots=True)
class Key[T]:
    """The key `value` of a row of `relation`."""

    relation: str
    value: T


@dataclass(frozen=True, slots=True)
class Record:
    """
    A record, or a value of the constructor `ctor` of a sum. `record["name"]` is the field `name`.
    """

    fields: "Mapping[str, Value]"
    ctor: str | None = None

    def __getitem__(self, name: str) -> "Value":
        return self.fields[name]


class Choice(enum.Enum):
    """
    A constructor of a sum of constructors without fields: `name` is its name and `value` its id.
    Each result has a class of its own for the sum, named as the sum is. Members of two of them are
    equal when the names of their sums, their names and their ids are.
    """

    def _parts(self) -> tuple[str, str, object]:
        return type(self).__name__, self.name, self.value

    def __eq__(self, other: object) -> bool:
        return isinstance(other, Choice) and self._parts() == other._parts()

    def __hash__(self) -> int:
        return hash(self._parts())


type Value = (
    None
    | bool
    | int
    | float
    | decimal.Decimal
    | str
    | bytes
    | Instant
    | Date
    | Time
    | DateTime
    | ZonedDateTime
    | Duration
    | Period
    | Some[Value]
    | Key[Value]
    | Record
    | enum.Enum
    | Sequence[Value]
)
"""A host value of any wire type. A set is a list."""

type Read = Callable[[Reader], Value]
type Write = Callable[[Writer, Any], None]
type Named[F] = list[tuple[str, F]]
"""The name of each field with what reads or writes it."""
type Parts[F] = list[tuple[Ctor, Named[F]]]
"""Each constructor of a sum with its fields."""
type Taken = tuple[bytes, list[tuple[str, Write, object]]]
"""What the encoding of a value of fields starts with, and each field with its writer and value."""


@dataclass(frozen=True, slots=True)
class Prelude:
    """The constructor ids of the prelude sums that have host types of their own."""

    false: int
    true: int
    none: int
    some: int

    def __post_init__(self) -> None:
        if len({self.false, self.true, self.none, self.some}) != 4:
            raise DescriptorError("two constructors of the prelude have one id")


def _of[T](cls: type[T], value: object) -> T:
    if not isinstance(value, cls):
        raise EncodeError(f"the value is no {cls.__name__}")
    return value


def _float(size: Literal[4, 8]) -> tuple[Read, Write]:
    layout, nan = ("<f", b"\0\0\xc0\x7f") if size == 4 else ("<d", b"\0\0\0\0\0\0\xf8\x7f")

    def read(r: Reader) -> float:
        data = r.take(size)
        value: float = struct.unpack(layout, data)[0]
        if (math.isnan(value) and data != nan) or (value == 0 and any(data)):
            raise MalformedError("a float is not canonical")
        return value

    def write(w: Writer, value: object) -> None:
        # A checker takes an int where a float is due.
        if not isinstance(value, float | int) or isinstance(value, bool):
            raise EncodeError("the value is no float")
        if value != value:
            return w.raw(nan)
        if value == 0 and math.copysign(1, value) < 0:
            raise EncodeError("-0.0 has no encoding")
        data = nan
        try:
            data = struct.pack(layout, value)
        except (OverflowError, struct.error):
            pass
        if struct.unpack(layout, data)[0] != value:
            raise EncodeError(f"the value is no F{8 * size}: round it first")
        w.raw(data)

    return read, write


def _span[T: (Instant, Time, DateTime, Duration)](cls: type[T]) -> tuple[Read, Write]:
    return lambda r: cls(r.signed(8)), lambda w, value: w.signed(_of(cls, value).micros, 8)


def _integer(size: int) -> tuple[Read, Write]:
    return lambda r: r.signed(size), lambda w, value: w.signed(value, size)


def _write_uuid(w: Writer, value: object) -> None:
    if len(_of(bytes, value)) != 16:
        raise EncodeError("a uuid is no 16 bytes")
    w.raw(_of(bytes, value))


def _write_zoned(w: Writer, value: object) -> None:
    zoned = _of(ZonedDateTime, value)
    w.signed(_of(DateTime, zoned.local).micros, 8)
    w.text(zoned.zone)
    w.signed(zoned.offset, 4)


def _write_period(w: Writer, value: object) -> None:
    period = _of(Period, value)
    w.signed(period.months, 4)
    w.signed(period.days, 4)


BASE: dict[Base, tuple[Read, Write]] = {
    Base.I8: _integer(1),
    Base.I16: _integer(2),
    Base.I32: _integer(4),
    Base.I64: _integer(8),
    Base.F32: _float(4),
    Base.F64: _float(8),
    Base.Text: (Reader.text, Writer.text),
    Base.Bytes: (Reader.blob, Writer.blob),
    Base.SortKey: (Reader.blob, Writer.blob),
    Base.Uuid: (lambda r: r.take(16), _write_uuid),
    Base.Instant: _span(Instant),
    Base.Date: (lambda r: Date(r.signed(4)), lambda w, value: w.signed(_of(Date, value).days, 4)),
    Base.Time: _span(Time),
    Base.DateTime: _span(DateTime),
    Base.ZonedDateTime: (
        lambda r: ZonedDateTime(DateTime(r.signed(8)), r.text(), r.signed(4)),
        _write_zoned,
    ),
    Base.Duration: _span(Duration),
    Base.Period: (lambda r: Period(r.signed(4), r.signed(4)), _write_period),
}


def decimal_reader(scale: int) -> Read:
    def read(r: Reader) -> decimal.Decimal:
        unscaled = r.signed(16)
        digits = tuple(map(int, str(abs(unscaled))))
        return decimal.Decimal((int(unscaled < 0), digits, -scale))

    return read


# Its traps refuse what is not exact, and its exponents let every Decimal be asked.
_EXACT = decimal.Context(
    prec=60,
    Emin=decimal.MIN_EMIN,
    Emax=decimal.MAX_EMAX,
    traps=[decimal.Inexact, decimal.InvalidOperation],
)


def decimal_writer(scale: int) -> Write:
    unit = decimal.Decimal((0, (1,), -scale))

    def write(w: Writer, value: object) -> None:
        if not _of(decimal.Decimal, value).is_finite():
            raise EncodeError("the decimal is no number")
        why = ""
        unscaled = 0
        try:
            exact = _of(decimal.Decimal, value).quantize(unit, context=_EXACT)
            unscaled = int(exact.scaleb(scale, context=_EXACT))
        except decimal.Inexact:
            why = f"the decimal has more than {scale} digits after its point"
        except decimal.InvalidOperation:
            why = "the decimal is outside 128 bits"
        if why:
            raise EncodeError(why)
        w.signed(unscaled, 16)

    return write


# A name an Enum gives a meaning of its own, such as `mro` or `__init__`, is none of these.
_CTOR = re.compile("[A-Z][A-Za-z0-9_]*")


def _choices(type: SumType) -> dict[int, Choice]:
    """Returns the host value of each constructor of `type`, a sum without fields, by its id."""
    if "\0" in type.name or not all(_CTOR.fullmatch(c.name) for c in type.ctors):
        raise MalformedError("a sum has a name the language does not allow")
    make = cast(Callable[..., Sequence[Choice]], Choice)
    made = make(type.name, [(c.name, c.tag) for c in type.ctors], module=__name__)
    return {ctor.tag: choice for ctor, choice in zip(type.ctors, made, strict=True)}


type _Form = Literal["bool", "option", "choice", "record"]


class Codec:
    """
    Makes the readers and writers of the values of a type by the type alone, given the prelude's
    constructor ids. Each takes one frame of Python's stack for each level the type nests.
    """

    def __init__(self, prelude: Prelude) -> None:
        self.prelude = prelude

    def form(self, type: SumType) -> _Form:
        """Returns which host values `type` has."""
        ids = {c.tag for c in type.ctors}
        # An anonymous sum numbers its constructors from 1, as the prelude does.
        if type.name and ids <= {self.prelude.false, self.prelude.true}:
            return "bool"
        if type.name and ids <= {self.prelude.none, self.prelude.some}:
            if all(len(c.fields) == 1 for c in type.ctors if c.tag == self.prelude.some):
                return "option"
        return "record" if any(c.fields for c in type.ctors) else "choice"

    def nullable(self, type: Type) -> bool:
        """Returns whether `type` is `()` or an `Option`, through any newtype or key."""
        while isinstance(type, NewtypeType | KeyType):
            type = type.inner if isinstance(type, NewtypeType) else type.value
        if isinstance(type, SumType):
            return self.form(type) == "option"
        return type == RecordType("", ())

    def _wraps(self, type: SumType) -> bool:
        """Returns whether the `Option` `type` holds its value in a `Some`."""
        return any(self.nullable(f.type) for c in type.ctors for f in c.fields)

    def reader(self, type: Type) -> Read:
        """Returns what reads a value of `type`."""
        match type:
            case Base():
                return BASE[type][0]
            case DecimalType(scale):
                return decimal_reader(scale)
            case RecordType("", ()):
                return lambda _: None
            case RecordType():
                make = _recorder(None, [f.name for f in type.fields])
                return struct_reader(make, [self.reader(f.type) for f in type.fields])
            case SumType():
                parts = [
                    (c, [(f.name, self.reader(f.type)) for f in c.fields]) for c in type.ctors
                ]
                return self.sum_reader(type, parts)
            case SetType(element):
                return set_reader(self.reader(element))
            case KeyType(relation, _, held):
                return struct_reader(partial(Key, relation), [self.reader(held)])
            case NewtypeType(_, inner):
                return self.reader(inner)

    def sum_reader(self, type: SumType, parts: Parts[Read]) -> Read:
        form = self.form(type)
        if form == "record":
            return _variant_reader(parts)
        if form == "choice":
            return choice_reader(_choices(type))
        if form == "bool":
            return choice_reader({c.tag: c.tag == self.prelude.true for c in type.ctors})
        present = next((read for _, fields in parts for _, read in fields), None)
        if present is None:
            return choice_reader({c.tag: None for c in type.ctors})
        make: Callable[..., Value] = Some if self._wraps(type) else lambda value: value
        some = (self.prelude.some, make, [present])
        none = (self.prelude.none, lambda: None, list[Read]())
        return union_reader([some] if len(type.ctors) == 1 else [none, some])

    def variant(self, type: SumType) -> Callable[[Reader], Record]:
        """Returns what reads a value of `type` as a Record, whatever its form."""
        return _variant_reader(
            [(c, [(f.name, self.reader(f.type)) for f in c.fields]) for c in type.ctors]
        )

    def writer(self, type: Type) -> Write:
        """Returns what appends a host value of `type`, raising an EncodeError for any other."""
        match type:
            case Base():
                return BASE[type][1]
            case DecimalType(scale):
                return decimal_writer(scale)
            case RecordType("", ()):
                return write_unit
            case RecordType(_, fields):
                named = [(f.name, self.writer(f.type)) for f in fields]
                return struct_writer(_taker({None: (b"", named)}))
            case SumType(_, ctors):
                parts = [(c, [(f.name, self.writer(f.type)) for f in c.fields]) for c in ctors]
                return self.sum_writer(type, parts)
            case SetType(element):
                return set_writer(self.writer(element))
            case KeyType(relation, _, held):
                return _key_writer(relation, self.writer(held))
            case NewtypeType(_, inner):
                return self.writer(inner)
            case _:
                raise EncodeError("the type is no Type")

    def sum_writer(self, type: SumType, parts: Parts[Write]) -> Write:
        form = self.form(type)
        heads = {c.tag: head_of(c, type) for c in type.ctors}
        if form == "record":
            return struct_writer(_taker({c.name: (heads[c.tag], fields) for c, fields in parts}))
        names = {c.name: heads[c.tag] for c in type.ctors}
        wraps = self._wraps(type)
        prelude = self.prelude
        held = next((write for _, fields in parts for _, write in fields), None)

        def write(w: Writer, value: object) -> None:
            if form == "choice":
                head = names.get(value.name) if isinstance(value, enum.Enum) else None
            elif form == "bool":
                head = heads.get(prelude.true if value else prelude.false)
                head = head if isinstance(value, bool) else None
            else:
                head = heads.get(prelude.none if value is None else prelude.some)
            if head is None:
                raise EncodeError("the value is of no constructor of its sum")
            w.raw(head)
            if form == "option" and value is not None and held is not None:
                held(w, _of(Some, value).value if wraps else value)

        return write


def head_of(ctor: Ctor, type: SumType) -> bytes:
    """Returns what a value of `ctor` starts with: its tag, or nothing in a sum of it alone."""
    w = Writer()
    if len(type.ctors) > 1:
        w.uvarint(ctor.tag)
    return bytes(w.data)


def struct_reader(make: Callable[..., Any], fields: list[Read]) -> Read:
    """Returns what reads a value of each of `fields` and passes them to `make`."""
    return lambda r: make(*[read(r) for read in fields])


def union_reader(ctors: list[tuple[int, Callable[..., Any], list[Read]]]) -> Read:
    """
    Returns what reads a value of a sum, each constructor its tag, what makes a value of it and what
    reads its fields.
    """
    if len(ctors) == 1:
        return struct_reader(*ctors[0][1:])
    by_tag = {tag: (make, fields) for tag, make, fields in ctors}

    def read(r: Reader) -> Value:
        found = by_tag.get(r.uvarint())
        if found is None:
            raise MalformedError("a sum has no constructor of a value's tag")
        make, fields = found
        value: Value = make(*[read(r) for read in fields])
        return value

    return read


def choice_reader(values: Mapping[int, Value]) -> Read:
    """Returns what reads a value of a sum without fields, given the value of each tag."""
    if len(values) == 1:
        (only,) = values.values()
        return lambda _: only

    def read(r: Reader) -> Value:
        tag = r.uvarint()
        if tag not in values:
            raise MalformedError("a sum has no constructor of a value's tag")
        return values[tag]

    return read


def _recorder(ctor: str | None, names: list[str]) -> Callable[..., Record]:
    return lambda *held: Record(dict(zip(names, held, strict=True)), ctor)


def _variant_reader(parts: Parts[Read]) -> Callable[[Reader], Record]:
    ctors = [
        (c.tag, _recorder(c.name, [name for name, _ in fields]), [read for _, read in fields])
        for c, fields in parts
    ]
    return cast(Callable[[Reader], Record], union_reader(ctors))


def set_reader(element: Read) -> Read:
    def read(r: Reader) -> list[Value]:
        out: list[Value] = []
        last = None
        count = r.count()
        for _ in range(count):
            start = r.at
            out.append(element(r))
            encoded = r.since(start) if count > 1 else b""
            if last is not None and last >= encoded:
                raise MalformedError("a set's elements are not in ascending order")
            last = encoded
        return out

    return read


def write_unit(w: Writer, value: object) -> None:
    if value is not None:
        raise EncodeError("the value of () is None")


def _taker(ctors: dict[str | None, tuple[bytes, Named[Write]]]) -> Callable[[object], Taken]:
    def take(value: object) -> Taken:
        name = value.ctor if isinstance(value, Record) else 0
        found = ctors.get(name) if name is None or isinstance(name, str) else None
        if found is None or not isinstance(value, Record):
            raise EncodeError("the value is no Record of a constructor of its type")
        head, fields = found
        held = value.fields
        if not isinstance(held, Mapping):
            raise EncodeError("the fields of a Record are no mapping")
        for field, _ in fields:
            if field not in held:
                raise EncodeError(f"the field {field} is missing")
        if len(held) != len(fields):
            raise EncodeError("a Record holds a field its type lacks")
        return head, [(field, put, held[field]) for field, put in fields]

    return take


def struct_writer(take: Callable[[object], Taken]) -> Write:
    """Returns what appends a value of fields as `take` takes it apart."""

    def write(w: Writer, value: object) -> None:
        head, fields = take(value)
        w.raw(head)
        for field, put, held in fields:
            try:
                put(w, held)
            except EncodeError as e:
                e.within(f"the field {field}")
                raise

    return write


def set_writer(element: Write) -> Write:
    def write(w: Writer, value: object) -> None:
        encoded = []
        for i, each in enumerate(_of(list, value)):
            one = Writer()
            try:
                element(one, each)
            except EncodeError as e:
                e.within(f"the element {i}")
                raise
            encoded.append(bytes(one.data))
        encoded.sort()
        if any(a == b for a, b in zip(encoded, encoded[1:], strict=False)):
            raise EncodeError("a set holds one element twice")
        w.uvarint(len(encoded))
        w.raw(b"".join(encoded))

    return write


def _key_writer(relation: str, held: Write) -> Write:
    def write(w: Writer, value: object) -> None:
        if _of(Key, value).relation != relation:
            raise EncodeError(f"the value is no Key of {relation}")
        held(w, _of(Key, value).value)

    return write
