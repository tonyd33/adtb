use super::*;

#[test]
fn civil_round_trips() {
    for z in [-800_000, -1, 0, 1, 59, 365, 11_016, 18_000, 2_932_896] {
        let (y, m, d) = civil_from_days(z);
        assert_eq!(z, days_from_civil(y, m, d));
    }
    for (day, date) in [
        (0, (1970, 1, 1)),
        (-1, (1969, 12, 31)),
        (59, (1970, 3, 1)),
        (365, (1971, 1, 1)),
        (11_016, (2000, 2, 29)),
        (11_017, (2000, 3, 1)),
        (-25_508, (1900, 3, 1)),
    ] {
        assert_eq!(date, civil_from_days(day), "day {day}");
    }
}
