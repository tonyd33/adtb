"""The dates, times and spans of the wire, which reach further than those of `datetime`."""

import datetime as dt
import zoneinfo
from dataclasses import dataclass
from typing import Self

from .errors import ConversionError

_MICRO = dt.timedelta(microseconds=1)
_SECOND = dt.timedelta(seconds=1)
_EPOCH = dt.datetime(1970, 1, 1)
_DAY = 86_400_000_000


def _after[T: (dt.date, dt.datetime)](epoch: T, kind: str, *, days: int = 0, micros: int = 0) -> T:
    try:
        return epoch + dt.timedelta(days=days, microseconds=micros)
    except OverflowError:
        pass
    # Raised out of the handler: the error it caught, which would be its context, quotes the value.
    raise ConversionError(f"the {kind} is outside the range of datetime.{type(epoch).__name__}")


@dataclass(frozen=True, slots=True)
class Instant:
    """Microseconds since 1970-01-01T00:00:00Z on the smeared time scale."""

    micros: int

    def to_datetime(self) -> dt.datetime:
        """Returns it as an aware `datetime` in UTC."""
        return _after(_EPOCH, "Instant", micros=self.micros).replace(tzinfo=dt.UTC)

    @classmethod
    def from_datetime(cls, at: dt.datetime) -> Self:
        if at.utcoffset() is None:
            raise ConversionError("a datetime without an offset is no Instant")
        return cls((at - _EPOCH.replace(tzinfo=dt.UTC)) // _MICRO)


@dataclass(frozen=True, slots=True)
class Date:
    """Days since 1970-01-01."""

    days: int

    def to_date(self) -> dt.date:
        return _after(_EPOCH.date(), "Date", days=self.days)

    @classmethod
    def from_date(cls, date: dt.date) -> Self:
        if isinstance(date, dt.datetime):
            raise ConversionError("a datetime is no Date: take its date()")
        return cls((date - _EPOCH.date()).days)


@dataclass(frozen=True, slots=True)
class Time:
    """Microseconds since midnight."""

    micros: int

    def to_time(self) -> dt.time:
        if not 0 <= self.micros < _DAY:
            raise ConversionError("the Time is outside the range of datetime.time")
        return _after(_EPOCH, "Time", micros=self.micros).time()

    @classmethod
    def from_time(cls, time: dt.time) -> Self:
        if time.tzinfo is not None:
            raise ConversionError("a time with a zone is no Time")
        return cls((dt.datetime.combine(_EPOCH, time) - _EPOCH) // _MICRO)


@dataclass(frozen=True, slots=True)
class DateTime:
    """Microseconds since 1970-01-01T00:00:00 civil."""

    micros: int

    def to_datetime(self) -> dt.datetime:
        """Returns it as a naive `datetime`."""
        return _after(_EPOCH, "DateTime", micros=self.micros)

    @classmethod
    def from_datetime(cls, at: dt.datetime) -> Self:
        if at.tzinfo is not None:
            raise ConversionError("a datetime with a zone is no DateTime")
        return cls((at - _EPOCH) // _MICRO)


def _zone(name: str) -> zoneinfo.ZoneInfo:
    try:
        return zoneinfo.ZoneInfo(name)
    except (LookupError, ValueError, OSError):
        pass
    raise ConversionError("this host has no rules of the zone of the ZonedDateTime")


@dataclass(frozen=True, slots=True)
class ZonedDateTime:
    """A civil date and time in the IANA zone `zone`, `offset` seconds from UTC."""

    local: DateTime
    zone: str
    offset: int

    def to_datetime(self) -> dt.datetime:
        """
        Returns it as a `datetime` of a `ZoneInfo`. Raises a ConversionError too when this host has
        no rules of the zone, or rules that give another offset then.
        """
        naive = _after(_EPOCH, "ZonedDateTime", micros=self.local.micros)
        for fold in (0, 1):
            at = naive.replace(tzinfo=_zone(self.zone), fold=fold)
            if at.utcoffset() == self.offset * _SECOND:
                return at
        raise ConversionError("this host's rules give the ZonedDateTime another offset")

    @classmethod
    def from_datetime(cls, at: dt.datetime) -> Self:
        """Returns `at`, whose `tzinfo` is a `ZoneInfo` made by its name."""
        offset = at.utcoffset()
        name = at.tzinfo.key if isinstance(at.tzinfo, zoneinfo.ZoneInfo) else None
        if offset is None or name is None:
            raise ConversionError("a datetime without the name of a zone is no ZonedDateTime")
        return cls(DateTime.from_datetime(at.replace(tzinfo=None)), name, offset // _SECOND)


@dataclass(frozen=True, slots=True)
class Duration:
    """A span of `micros` microseconds."""

    micros: int

    def to_timedelta(self) -> dt.timedelta:
        try:
            return dt.timedelta(microseconds=self.micros)
        except OverflowError:
            pass
        raise ConversionError("the Duration is outside the range of datetime.timedelta")

    @classmethod
    def from_timedelta(cls, span: dt.timedelta) -> Self:
        return cls(span // _MICRO)


@dataclass(frozen=True, slots=True)
class Period:
    """A number of months and one of days. No type of `datetime` holds months."""

    months: int
    days: int
