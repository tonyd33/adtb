import enum
import struct
from typing import Any

import adtb
from adtb import Base, Ctor, DecimalType, Field, KeyType, NewtypeType, RecordType, SetType, SumType
from adtb.value import Codec

type Json = None | bool | int | str | list[Json] | dict[str, Json]


def _bits(layout: str, value: float) -> str:
    # Python makes no NaN but the one a value's encoding holds.
    return struct.pack(layout, value).hex()


def _held(value: Any, field: str) -> Any:
    """Returns the field `field` of a record, of ad hoc text's or of a class of generated code."""
    return value.fields[field] if isinstance(value, adtb.Record) else getattr(value, field)


def _ctor_of(type: SumType, value: Any) -> Ctor:
    """
    Returns the constructor of `type` that `value` is of. A class of generated code is named for the
    sum and then for its constructor.
    """
    if isinstance(value, enum.Enum):
        named = [c for c in type.ctors if c.name == value.name]
    elif isinstance(value, adtb.Record):
        named = [c for c in type.ctors if c.name == value.ctor]
    else:
        of = value.__class__.__name__
        named = [c for c in type.ctors if of.endswith(c.name)]
        named = sorted(named, key=lambda c: len(c.name))[-1:]
    if len(named) != 1:
        raise ValueError(f"a value is of no constructor of {type.name}")
    return named[0]


def _case(codec: Codec, name: str, fields: tuple[Field, ...], value: Any) -> Json:
    held = {f.name: render(codec, f.type, _held(value, f.name)) for f in fields}
    return {"ctor": name, "fields": held}


def render(codec: Codec, type: adtb.Type, value: Any) -> Json:
    """Returns the value JSON of a trace for `value`, a host value of `type`."""
    match type:
        case Base.I8 | Base.I16 | Base.I32 | Base.Text:
            plain: Json = value
            return plain
        case Base.I64:
            return str(value)
        case Base.F32:
            return _bits(">f", value)
        case Base.F64:
            return _bits(">d", value)
        case DecimalType(scale):
            sign, digits, exponent = value.as_tuple()
            if exponent != -scale:
                raise ValueError("a decimal read has another scale than its type")
            return str((-1) ** sign * int("".join(map(str, digits))))
        case Base.Bytes | Base.SortKey | Base.Uuid:
            shown: str = value.hex()
            return shown
        case Base.Date:
            days: int = value.days
            return days
        case Base.ZonedDateTime:
            local = str(value.local.micros)
            return {"local": local, "zone": value.zone, "offset": value.offset}
        case Base.Period:
            return {"months": value.months, "days": value.days}
        case Base():
            return str(value.micros)
        case RecordType(_, fields):
            return {f.name: render(codec, f.type, _held(value, f.name)) for f in fields}
        case SumType():
            form = codec.form(type)
            if form == "bool":
                return {"ctor": str(value), "fields": {}}
            if form != "option":
                ctor = _ctor_of(type, value)
                return _case(codec, ctor.name, ctor.fields, value)
            if value is None:
                return {"ctor": "None", "fields": {}}
            (some,) = [c.fields[0] for c in type.ctors if c.fields]
            inner = value.value if codec.nullable(some.type) else value
            return {"ctor": "Some", "fields": {some.name: render(codec, some.type, inner)}}
        case SetType(element):
            return [render(codec, element, each) for each in value]
        case KeyType(_, _, of):
            return render(codec, of, value.value)
        case NewtypeType(_, of):
            return render(codec, of, value)
