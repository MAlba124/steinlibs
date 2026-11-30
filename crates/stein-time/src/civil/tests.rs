use super::*;

pub fn at(y: i64, mo: i64, d: i64, h: i64, mi: i64) -> i64 {
    days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60
}

#[test]
fn round_trips() {
    for t in [
        0,
        951_782_400,
        1_790_000_000,
        -86_400,
        4_102_444_800,
        -62_135_596_800,
    ] {
        let c = Civil::of(t);
        let back = at(
            c.year,
            i64::from(c.month),
            i64::from(c.day),
            i64::from(c.hour),
            i64::from(c.minute),
        ) + i64::from(c.second);
        assert_eq!(back, t, "{t}");
    }
}

#[test]
fn known_dates() {
    let c = Civil::of(0);
    assert_eq!(
        (c.year, c.month, c.day, c.weekday, c.yday),
        (1970, 1, 1, 4, 0)
    );
    let c = Civil::of(at(2024, 2, 29, 23, 59) + 7);
    assert_eq!(
        (c.year, c.month, c.day, c.hour, c.minute, c.second),
        (2024, 2, 29, 23, 59, 7)
    );
    assert_eq!(c.weekday, 4, "a Thursday");
    assert_eq!(c.yday, 59);
    let c = Civil::of(at(2026, 12, 31, 12, 0));
    assert_eq!(c.yday, 364);
    assert_eq!(Civil::of(at(1969, 12, 31, 23, 59)).year, 1969);
}

#[test]
fn month_lengths() {
    assert_eq!(days_in_month(2024, 2), 29);
    assert_eq!(days_in_month(2100, 2), 28);
    assert_eq!(days_in_month(2000, 2), 29);
    assert_eq!(days_in_month(2026, 12), 31);
    assert_eq!(days_in_month(2026, 4), 30);
}
