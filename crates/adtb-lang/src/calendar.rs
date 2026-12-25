//! Convert between civil dates and day counts.

#[cfg(test)]
#[path = "tests/calendar.rs"]
mod tests;

pub const MICROS_PER_DAY: i64 = 86_400_000_000;

/// Returns the days since 1970-01-01 of a proleptic Gregorian date.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A date of the proleptic Gregorian calendar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CivilDate {
    pub year: i64,
    pub month: u32,
    pub day: u32,
}

/// Returns the date of a count of days since 1970-01-01.
pub fn civil_from_days(z: i64) -> CivilDate {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    CivilDate {
        year: if m <= 2 { y + 1 } else { y },
        month: m,
        day: d,
    }
}

pub fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        _ => 28,
    }
}

/// Returns the microseconds of time of day `tod` on day `days`, or `None` outside an `I64`.
pub fn at_day(days: i64, tod: i64) -> Option<i64> {
    i64::try_from(i128::from(days) * i128::from(MICROS_PER_DAY) + i128::from(tod)).ok()
}

/// Returns whether a count of days names a `Date`: a day some microsecond of which is an
/// `Instant`.
pub fn date_in_range(days: i64) -> bool {
    let lo = i64::MIN.div_euclid(MICROS_PER_DAY);
    let hi = i64::MAX.div_euclid(MICROS_PER_DAY);
    lo <= days && days <= hi
}

/// Returns whether a count of microseconds since midnight names a `Time`.
pub fn time_in_range(micros: i64) -> bool {
    (0..MICROS_PER_DAY).contains(&micros)
}
