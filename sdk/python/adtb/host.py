"""What generated code is made of: the hosts of its types and the calls of its bundle."""

import enum
import functools
from collections.abc import Callable, Sequence
from dataclasses import dataclass, fields
from typing import TYPE_CHECKING, Any, Literal, cast, overload, override

from .edition import edition
from .errors import AdtbError, DescriptorError, EncodeError, IncompleteError
from .messages import Binding, End, Got, Kind
from .request import Called, CallReply, Collector
from .value import (
    BASE,
    Codec,
    Named,
    Read,
    Some,
    Taken,
    Write,
    choice_reader,
    decimal_reader,
    decimal_writer,
    head_of,
    set_reader,
    set_writer,
    struct_reader,
    struct_writer,
    union_reader,
    write_unit,
)
from .wire import whole, written
from .wiretype import (
    Base,
    Ctor,
    DecimalType,
    Field,
    KeyType,
    NewtypeType,
    RecordType,
    SetType,
    SumType,
    Type,
)

if TYPE_CHECKING:
    import decimal

    from .client import Client
    from .temporal import Date, DateTime, Duration, Instant, Period, Time, ZonedDateTime


class Host[T]:
    """Encodes and decodes the values of the type `type`, whose host type is `T`."""

    def __init__(self, type: Type, read: Read, write: Write) -> None:
        self.type = type
        self.read = read
        self.write = write

    def encode(self, value: T) -> bytes:
        """Returns the encoding of `value`, raising an EncodeError when it is none of the type."""
        return written(lambda w: self.write(w, value))

    def decode(self, data: bytes) -> T:
        """Returns the value `data` holds, raising a MalformedError when it holds none."""
        return cast(T, whole(data, self.read))

    @property
    def field(self) -> T:
        """
        This host, where a value of the class of a record stands for the record: its fields hold
        hosts, and a checker refuses one whose host type is not the field's.
        """
        return cast(T, self)

    def arg(self, name: str, value: T) -> "Arg":
        """Returns the argument `value` of the parameter `name`."""
        return Arg(name, self, value)


type _Fields = list[tuple[str, Host[Any]]]


class SetHost[T](Host[list[T]]):
    """The host of the sets of the values of `element`."""

    def __init__(self, element: Host[T]) -> None:
        super().__init__(
            SetType(element.type), set_reader(element.read), set_writer(element.write)
        )
        self.element = element


class KeyHost[T](Host[T]):
    """The host of the keys of a relation that name a row of a constructor in `ctors`."""

    def __init__(self, relation: str, of: type[T], held: Host[Any], ctors: Sequence[int]) -> None:
        super().__init__(
            KeyType(relation, tuple(ctors), held.type),
            struct_reader(of, [held.read]),
            struct_writer(_taker({of: (b"", [("value", held.write)])})),
        )
        self._made = relation, of, held

    def only(self, *ctors: int) -> "KeyHost[T]":
        """Returns the host of the keys that name a row of a constructor in `ctors`."""
        return KeyHost(*self._made, ctors)


class ChoiceHost[E: enum.Enum](Host[E]):
    """The host of a sum of constructors without fields, each a member of an Enum by its id."""

    def __init__(self, name: str, members: Sequence[E]) -> None:
        type = SumType(name, tuple(Ctor(m.value, m.name) for m in members))
        heads = {m: head_of(c, type) for m, c in zip(members, type.ctors, strict=True)}

        def write(w: Any, value: object) -> None:
            head = heads.get(cast(E, value)) if isinstance(value, enum.Enum) else None
            if head is None:
                raise EncodeError("the value is of no constructor of its sum")
            w.raw(head)

        super().__init__(type, choice_reader({m.value: m for m in members}), write)
        self._name = name

    def only[S](self, *members: S) -> Host[S]:
        """Returns the host of `members` alone."""
        return cast(Host[S], ChoiceHost(self._name, cast(Sequence[E], members)))


class SumHost[T](Host[T]):
    """The host of any other sum, each constructor a class: `ctors` holds its id, name and host."""

    def __init__(self, name: str, ctors: Sequence[tuple[int, str, type[T], _Fields]]) -> None:
        held = {
            of: Ctor(tag, ctor, tuple(Field(name, host.type) for name, host in fields))
            for tag, ctor, of, fields in ctors
        }
        type = SumType(name, tuple(held.values()))
        parts = {
            of: (head_of(held[of], type), [(name, host.write) for name, host in fields])
            for _, _, of, fields in ctors
        }
        super().__init__(
            type,
            union_reader([(tag, of, [h.read for _, h in fields]) for tag, _, of, fields in ctors]),
            struct_writer(_taker(parts)),
        )
        self._name = name
        self._ctors = ctors

    def only[S](self, *classes: type[S]) -> Host[S]:
        """Returns the host of the values of `classes` alone."""
        ctors = [c for c in self._ctors if cast(type[S], c[2]) in classes]
        return cast(Host[S], SumHost(self._name, ctors))


def _taker(parts: dict[type[Any], tuple[bytes, Named[Write]]]) -> Callable[[object], Taken]:
    def take(value: object) -> Taken:
        found = parts.get(type(value))
        if found is None:
            names = " or a ".join(of.__name__ for of in parts)
            raise EncodeError(f"the value is no {names}")
        head, fields = found
        return head, [(name, write, getattr(value, name)) for name, write in fields]

    return take


def _hosts(pattern: Any) -> _Fields:
    """Returns the host each field of the dataclass `pattern` holds."""
    return [(f.name, getattr(pattern, f.name)) for f in fields(pattern)]


@dataclass(frozen=True, slots=True)
class Arg:
    """An argument of a call: the parameter's name and host and the value given."""

    name: str
    host: Host[Any]
    value: object

    def encoded(self) -> bytes:
        try:
            return self.host.encode(self.value)
        except EncodeError as e:
            e.within(f"the parameter {self.name}")
            raise


@dataclass(frozen=True, slots=True)
class Call[R]:
    """
    A call of a bundle with its arguments, `R` the host type of its result, to be made by
    `Client.run`, `Client.start` or `Client.request`.
    """

    binding: Binding
    kind: Kind
    ordinal: int
    args: tuple[Arg, ...]
    result: Host[R]

    def encoded(self) -> bytes:
        """Returns the encodings of the arguments, one after another."""
        return b"".join(arg.encoded() for arg in self.args)


@dataclass(frozen=True, slots=True)
class Returned[R]:
    """What a call returned."""

    value: R
    end: End


class Function[**P, R]:
    """
    A callable of a bundle. Call it with a client bound to the bundle, then its arguments by name.
    `of` takes the arguments alone and returns the Call that `Client.run` and its like make.

    Raises an IncompleteError when the call took effect but not all of its result arrived.
    """

    def __init__(self, of: Callable[P, Call[R]]) -> None:
        self.of = of
        functools.update_wrapper(self, of)

    def __call__(self, client: "Client", /, *args: P.args, **kwargs: P.kwargs) -> Returned[R]:
        return client.run(self.of(*args, **kwargs))


class Returning[R](Collector[Returned[R]]):
    """Collects the reply to a call whose result is of `host`."""

    def __init__(self, host: Host[R]) -> None:
        self._set = isinstance(host, SetHost)
        self._called = Called((host.element if isinstance(host, SetHost) else host).read, self._set)
        self.takes = self._called.takes

    @override
    def take(self, kind: Got, body: bytes) -> Returned[R] | AdtbError | None:
        whole = self._called.take(kind, body)
        if not isinstance(whole, CallReply):
            return whole
        if whole.end.incomplete:
            return IncompleteError(whole.rows, whole.end)
        return Returned(cast(R, whole.rows if self._set else whole.rows[0]), whole.end)


def _base(base: Base) -> Host[Any]:
    return Host(base, *BASE[base])


class Wire:
    """Makes the hosts and calls of the bundle `binding` binds, whose generated code names each."""

    I8: Host[int] = _base(Base.I8)
    I16: Host[int] = _base(Base.I16)
    I32: Host[int] = _base(Base.I32)
    I64: Host[int] = _base(Base.I64)
    F32: Host[float] = _base(Base.F32)
    F64: Host[float] = _base(Base.F64)
    Text: Host[str] = _base(Base.Text)
    Bytes: Host[bytes] = _base(Base.Bytes)
    SortKey: Host[bytes] = _base(Base.SortKey)
    Uuid: Host[bytes] = _base(Base.Uuid)
    Instant: "Host[Instant]" = _base(Base.Instant)
    Date: "Host[Date]" = _base(Base.Date)
    Time: "Host[Time]" = _base(Base.Time)
    DateTime: "Host[DateTime]" = _base(Base.DateTime)
    ZonedDateTime: "Host[ZonedDateTime]" = _base(Base.ZonedDateTime)
    Duration: "Host[Duration]" = _base(Base.Duration)
    Period: "Host[Period]" = _base(Base.Period)
    unit: Host[None] = Host(RecordType("", ()), lambda _: None, write_unit)

    def __init__(self, binding: Binding) -> None:
        """Raises a DescriptorError for a binding whose edition this client does not implement."""
        known = edition(binding.edition)
        if known is None:
            raise DescriptorError("this client does not implement the edition of the binding")
        self._binding = binding
        self._codec: Codec = known.codec

    def decimal(self, scale: int) -> "Host[decimal.Decimal]":
        return Host(DecimalType(scale), decimal_reader(scale), decimal_writer(scale))

    def _prelude(
        self, name: str, ctors: Sequence[tuple[Ctor, _Fields]], only: str | None
    ) -> Host[Any]:
        held = [c for c in ctors if only is None or c[0].name == only]
        type = SumType(f"prelude::{name}", tuple(c for c, _ in held))
        reads = [(c, [(name, host.read) for name, host in fields]) for c, fields in held]
        writes = [(c, [(name, host.write) for name, host in fields]) for c, fields in held]
        codec = self._codec
        return Host(type, codec.sum_reader(type, reads), codec.sum_writer(type, writes))

    def bool(self, only: Literal["False", "True"] | None = None) -> "Host[bool]":
        """Returns the host of `Bool`, or of its constructor `only`."""
        prelude = self._codec.prelude
        false, true = Ctor(prelude.false, "False"), Ctor(prelude.true, "True")
        return self._prelude("Bool", [(false, []), (true, [])], only)

    def _option(self, held: Host[Any], only: str | None) -> Host[Any]:
        prelude = self._codec.prelude
        some = Ctor(prelude.some, "Some", (Field("value", held.type),))
        return self._prelude(
            "Option", [(Ctor(prelude.none, "None"), []), (some, [("value", held)])], only
        )

    def none(self) -> Host[None]:
        """Returns the host of the constructor `None` of `Option`."""
        return self._option(self.unit, "None")

    def option[T](
        self, held: Host[T], only: Literal["Some"] | None = None
    ) -> Host[T | None]:
        """Returns the host of an `Option`, or of its constructor `only`."""
        if self._codec.nullable(held.type):
            raise DescriptorError("None is a value of what the Option holds")
        return self._option(held, only)

    def nested[T](
        self, held: Host[T], only: Literal["Some"] | None = None
    ) -> Host[Some[T] | None]:
        """Returns what `option` does, for a `held` that `None` is a value of."""
        if not self._codec.nullable(held.type):
            raise DescriptorError("None is no value of what the Option holds")
        return self._option(held, only)

    def set[T](self, element: Host[T]) -> SetHost[T]:
        return SetHost(element)

    def record[T](self, name: str, pattern: T) -> Host[T]:
        """
        Returns the host of a record, `name` empty for an anonymous one. `pattern` is of its class
        and holds the `field` of the host of each field.
        """
        of, held = type(pattern), _hosts(pattern)
        return Host(
            RecordType(name, tuple(Field(name, host.type) for name, host in held)),
            struct_reader(of, [host.read for _, host in held]),
            struct_writer(_taker({of: (b"", [(name, host.write) for name, host in held])})),
        )

    def choice[E: enum.Enum](self, name: str, members: type[E]) -> ChoiceHost[E]:
        """Returns the host of a sum of constructors without fields."""
        return ChoiceHost(name, tuple(members))

    def sum[T](self, name: str, *ctors: tuple[int, str, T]) -> SumHost[T]:
        """
        Returns the host of any other sum: the id and name of each constructor and its pattern, as
        `record` takes one.
        """
        return SumHost(name, [(tag, ctor, type(p), _hosts(p)) for tag, ctor, p in ctors])

    def key[T](self, relation: str, pattern: T, *ctors: int) -> KeyHost[T]:
        """
        Returns the host of the keys of `relation`, `ctors` the ids of the constructors whose rows
        they may name and `pattern` of their class, as `record` takes one.
        """
        ((_, held),) = _hosts(pattern)
        return KeyHost(relation, type(pattern), held, ctors)

    @overload
    def newtype[V](self, name: str, held: Host[V]) -> Host[V]: ...
    @overload
    def newtype[N, V](self, name: str, held: Host[V], of: Callable[[V], N]) -> Host[N]: ...
    def newtype(self, name: str, held: Host[Any], of: object = None) -> Host[Any]:
        """Returns the host of a newtype, `of` its NewType when it has one."""
        return Host(NewtypeType(name, held.type), held.read, held.write)

    def call[R](self, kind: Kind, ordinal: int, result: Host[R], *args: Arg) -> Call[R]:
        return Call(self._binding, kind, ordinal, args, result)
