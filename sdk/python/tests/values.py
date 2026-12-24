import math
from decimal import Decimal
from typing import Any

import adtb
from adtb import Base, Ctor, Field, Key, Record, RecordType, SetType, Some, SumType, Type, Value

UUID = bytes(range(16))
BOOL = SumType("prelude::Bool", (Ctor(1, "False"), Ctor(2, "True")))
UNIT = RecordType("", ())
SHADE = SumType("app::Shade", (Ctor(1040, "Light"), Ctor(1041, "Dark")))


def option(type: Type) -> SumType:
    return SumType("prelude::Option", (Ctor(4, "None"), Ctor(5, "Some", (Field("value", type),))))


_HEAD = (
    Field("id", adtb.KeyType("app::identities", (), Base.Uuid)),
    Field("user", adtb.KeyType("app::users", (1030,), Base.I64)),
)
IDENTITY = SumType(
    "app::Identity",
    (
        Ctor(1041, "EmailPass", (*_HEAD, Field("email", Base.Text), Field("hash", Base.Bytes))),
        Ctor(1042, "Google", (*_HEAD, Field("gid", Base.Text))),
    ),
)
GOOGLE = Record(
    {"id": Key("app::identities", UUID), "user": Key("app::users", 7), "gid": "g-123"}, "Google"
)
G_123 = "05 67 2d 31 32 33"
_GOOGLE = f"{UUID.hex()} 07 00 00 00 00 00 00 00 {G_123}"
_BY = SumType(
    "",
    (
        Ctor(1, "ByEmail", (Field("email", Base.Text),)),
        Ctor(2, "ByGoogle", (Field("gid", Base.Text),)),
    ),
)


def _alone(type: SumType, at: int) -> SumType:
    return SumType(type.name, (type.ctors[at],))


def dark() -> Value:
    """Returns the value of `SHADE` a result has, of a class made apart from any result's."""
    make: Any = adtb.Choice
    made: adtb.Choice = make("app::Shade", [("Dark", 1041)]).Dark
    return made


VALUES: list[tuple[Type, Value, str]] = [
    (Base.I8, -2, "fe"),
    (Base.I16, -2, "fe ff"),
    (Base.I32, 258, "02 01 00 00"),
    (Base.I64, -(2**63), "00 00 00 00 00 00 00 80"),
    (Base.F32, 1.5, "00 00 c0 3f"),
    (Base.F32, math.nan, "00 00 c0 7f"),
    (Base.F64, -0.1, "9a 99 99 99 99 99 b9 bf"),
    (Base.F64, math.nan, "00 00 00 00 00 00 f8 7f"),
    (adtb.DecimalType(2), Decimal("-0.01"), "ff" * 16),
    (adtb.DecimalType(0), Decimal(2**64), "00" * 8 + "01" + "00" * 7),
    (
        adtb.DecimalType(3),
        Decimal("-170141183460469231731687303715884105.728"),
        "00" * 15 + "80",
    ),
    (Base.Text, "é﻿", "05 c3 a9 ef bb bf"),
    (Base.Bytes, b"\0\xff", "02 00 ff"),
    (Base.SortKey, b"\7", "01 07"),
    (Base.Uuid, UUID, UUID.hex()),
    (Base.Instant, adtb.Instant(1), "01 00 00 00 00 00 00 00"),
    (Base.Date, adtb.Date(-1), "ff ff ff ff"),
    (Base.Time, adtb.Time(2), "02 00 00 00 00 00 00 00"),
    (Base.DateTime, adtb.DateTime(3), "03 00 00 00 00 00 00 00"),
    (
        Base.ZonedDateTime,
        adtb.ZonedDateTime(adtb.DateTime(1), "UTC", 3600),
        "01 00 00 00 00 00 00 00 03 55 54 43 10 0e 00 00",
    ),
    (Base.Duration, adtb.Duration(-1), "ff ff ff ff ff ff ff ff"),
    (Base.Period, adtb.Period(1, -1), "01 00 00 00 ff ff ff ff"),
    (UNIT, None, ""),
    (BOOL, True, "02"),
    (option(Base.Text), None, "04"),
    (option(Base.Text), "a", "05 01 61"),
    (option(option(Base.Text)), Some(None), "05 04"),
    (option(adtb.NewtypeType("app::N", option(Base.Text))), None, "04"),
    (option(UNIT), Some(None), "05"),
    (_alone(BOOL, 1), True, ""),
    (_alone(option(Base.Text), 1), "a", "01 61"),
    (_alone(option(Base.Text), 0), None, ""),
    (SHADE, dark(), "91 08"),
    (_alone(SHADE, 1), dark(), ""),
    (IDENTITY, GOOGLE, f"92 08 {_GOOGLE}"),
    (_alone(IDENTITY, 1), GOOGLE, _GOOGLE),
    (_BY, Record({"gid": "g-123"}, "ByGoogle"), f"02 {G_123}"),
    (
        RecordType("", (Field("name", Base.Text), Field("logins", SetType(Base.Text)))),
        Record({"name": "ann", "logins": ["g-123", "a@example.com"]}),
        f"03 61 6e 6e 02 {G_123} 0d 61 40 65 78 61 6d 70 6c 65 2e 63 6f 6d",
    ),
]
"""
Each type, a host value of it and its encoding, written out from the tables of the specification
and of the SDK's design.
"""
