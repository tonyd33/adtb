import datetime as dt
import unittest
import zoneinfo
from collections.abc import Callable

import adtb
from adtb import Date, DateTime, Duration, Instant, Time, ZonedDateTime

from ..held import silent

UTC = dt.UTC
DAY = 86_400_000_000
FIRST = -719_162
"""The days from 1970-01-01 to 0001-01-01, the first date of `datetime`."""
LAST = 2_932_896
"""The days from 1970-01-01 to 9999-12-31, the last date of `datetime`."""


class TemporalTest(unittest.TestCase):
    def test_each_converts_to_its_type_of_datetime_and_back(self) -> None:
        self.assertEqual((FIRST, LAST), (1 - 719_163, 3_652_059 - 719_163))
        instants = [
            (0, dt.datetime(1970, 1, 1, tzinfo=UTC)),
            (-1, dt.datetime(1969, 12, 31, 23, 59, 59, 999_999, UTC)),
            (FIRST * DAY, dt.datetime(1, 1, 1, tzinfo=UTC)),
            ((LAST + 1) * DAY - 1, dt.datetime(9999, 12, 31, 23, 59, 59, 999_999, UTC)),
        ]
        for micros, at in instants:
            with self.subTest(at):
                self.assertEqual(Instant(micros).to_datetime(), at)
                self.assertEqual(Instant.from_datetime(at), Instant(micros))
                naive = at.replace(tzinfo=None)
                self.assertEqual(DateTime(micros).to_datetime(), naive)
                self.assertEqual(DateTime.from_datetime(naive), DateTime(micros))
        for days, date in [(FIRST, dt.date(1, 1, 1)), (LAST, dt.date(9999, 12, 31))]:
            self.assertEqual((Date(days).to_date(), Date.from_date(date)), (date, Date(days)))
        for micros, time in [(0, dt.time()), (DAY - 1, dt.time(23, 59, 59, 999_999))]:
            self.assertEqual((Time(micros).to_time(), Time.from_time(time)), (time, Time(micros)))
        for micros in (-(2**63), -1, 2**63 - 1):
            span = dt.timedelta(microseconds=micros)
            self.assertEqual(Duration(micros).to_timedelta(), span)
            self.assertEqual(Duration.from_timedelta(span), Duration(micros))
        east = dt.datetime(1970, 1, 1, 2, tzinfo=dt.timezone(dt.timedelta(hours=2)))
        self.assertEqual(Instant.from_datetime(east), Instant(0))

    def test_a_zoned_date_time_tells_the_two_hours_of_a_clock_set_back_apart(self) -> None:
        # Berlin sets its clocks back from 03:00 to 02:00 on 2026-10-25, from +02:00 to +01:00.
        berlin = zoneinfo.ZoneInfo("Europe/Berlin")
        local = DateTime.from_datetime(dt.datetime(2026, 10, 25, 2, 30))
        for offset, utc in [(7200, 0), (3600, 1)]:
            zoned = ZonedDateTime(local, "Europe/Berlin", offset)
            at = zoned.to_datetime()
            self.assertEqual((at.tzinfo, at.hour), (berlin, 2))
            self.assertEqual(at.astimezone(UTC), dt.datetime(2026, 10, 25, utc, 30, tzinfo=UTC))
            self.assertEqual(ZonedDateTime.from_datetime(at), zoned)

    def test_a_value_outside_the_range_is_refused_by_its_type_and_never_shown(self) -> None:
        def zoned(micros: int) -> ZonedDateTime:
            return ZonedDateTime(DateTime(micros), "UTC", 0)

        cases: list[tuple[str, int, Callable[[int], object]]] = []
        for micros in (FIRST * DAY - 1, (LAST + 1) * DAY, -(2**63), 2**63 - 1):
            cases += [
                ("Instant", micros, lambda n: Instant(n).to_datetime()),
                ("DateTime", micros, lambda n: DateTime(n).to_datetime()),
                ("ZonedDateTime", micros, lambda n: zoned(n).to_datetime()),
            ]
        for days in (FIRST - 1, LAST + 1, -(2**31), 2**31 - 1):
            cases.append(("Date", days, lambda n: Date(n).to_date()))
        for micros in (-1, DAY, -(2**63), 2**63 - 1):
            cases.append(("Time", micros, lambda n: Time(n).to_time()))
        cases.append(("Duration", 10**20, lambda n: Duration(n).to_timedelta()))
        self.assertEqual(len(cases), 21)
        for name, given, convert in cases:
            with self.subTest(name, given=given):
                with self.assertRaises(adtb.ConversionError) as caught:
                    convert(given)
                why = f"the {name} is outside the range of datetime."
                self.assertIn(why, str(caught.exception))
                silent(self, caught.exception, str(abs(given)))

    def test_a_zone_or_offset_this_host_does_not_know_is_refused(self) -> None:
        for zone, offset in [("No/Such", 0), ("../zone", 0), ("", 0), ("Europe", 0), ("UTC", 60)]:
            with self.subTest(zone):
                with self.assertRaises(adtb.ConversionError) as caught:
                    ZonedDateTime(DateTime(0), zone, offset).to_datetime()
                silent(self, caught.exception, "No/Such", "../zone")

    def test_a_datetime_with_or_without_a_zone_is_no_value_of_the_other_type(self) -> None:
        naive, aware = dt.datetime(2026, 1, 1), dt.datetime(2026, 1, 1, tzinfo=UTC)
        cases: list[Callable[[], object]] = [
            lambda: Instant.from_datetime(naive),
            lambda: DateTime.from_datetime(aware),
            lambda: ZonedDateTime.from_datetime(naive),
            lambda: ZonedDateTime.from_datetime(aware),
            lambda: Date.from_date(naive),
            lambda: Time.from_time(aware.timetz()),
        ]
        for convert in cases:
            self.assertRaises(adtb.ConversionError, convert)
