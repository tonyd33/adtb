use super::*;

/// The days of the 400 years after which the Gregorian calendar repeats.
const CYCLE: i64 = 146_097;

/// Returns the days of month `m` of year `y` of the proleptic Gregorian calendar.
fn month_len(y: i64, m: u32) -> u32 {
    match m {
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn date(year: i64, month: u32, day: u32) -> CivilDate {
    CivilDate { year, month, day }
}

/// Returns the date after `of`.
fn next(of: CivilDate) -> CivilDate {
    let CivilDate { year, month, day } = of;
    if day < month_len(year, month) {
        date(year, month, day + 1)
    } else if month < 12 {
        date(year, month + 1, 1)
    } else {
        date(year + 1, 1, 1)
    }
}

#[test]
fn each_date_of_two_cycles_at_each_end_and_around_1970_follows_the_day_before_and_round_trips() {
    for (day, of) in [
        (0, date(1970, 1, 1)),
        (-1, date(1969, 12, 31)),
        (59, date(1970, 3, 1)),
        (365, date(1971, 1, 1)),
        (11_016, date(2000, 2, 29)),
        (11_017, date(2000, 3, 1)),
        (-25_508, date(1900, 3, 1)),
    ] {
        assert_eq!(of, civil_from_days(day), "day {day}");
    }
    let lo = i64::MIN.div_euclid(MICROS_PER_DAY);
    let hi = i64::MAX.div_euclid(MICROS_PER_DAY);
    assert_eq!(
        (true, true, false, false),
        (
            date_in_range(lo),
            date_in_range(hi),
            date_in_range(lo - 1),
            date_in_range(hi + 1)
        )
    );
    for days in [lo..=lo + 2 * CYCLE, -CYCLE..=CYCLE, hi - 2 * CYCLE..=hi] {
        let mut of = civil_from_days(*days.start());
        for day in days {
            let CivilDate {
                year: y,
                month: m,
                day: d,
            } = of;
            assert_eq!(of, civil_from_days(day), "day {day}");
            assert_eq!(day, days_from_civil(y, m, d), "{of:?}");
            assert_eq!(month_len(y, m), days_in_month(y, m), "{of:?}");
            of = next(of);
        }
    }
}
