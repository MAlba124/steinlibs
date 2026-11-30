use super::*;
use crate::{Tz, days_from_civil, parse_rule};

fn at(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
    days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s
}

fn f(fmt: &str, tz: &Tz<'_>, t: i64) -> std::string::String {
    let mut out = [0u8; 128];
    let n = format(&mut out, fmt, &tz.local(t)).unwrap();
    std::string::String::from_utf8(out[..n].to_vec()).unwrap()
}

#[test]
fn barrys_clock() {
    let tz = Tz::from_rule(parse_rule(b"CET-1CEST,M3.5.0,M10.5.0/3").unwrap());
    let t = at(2026, 9, 25, 12, 7, 5);
    assert_eq!(f("%d/%m %R", &tz, t), "25/09 14:07");
    assert_eq!(
        f("%a %e %b %Y %T %Z %z", &tz, t),
        "Fri 25 Sep 2026 14:07:05 CEST +0200"
    );
    assert_eq!(
        f("%A %B %-d, %I:%M %p", &tz, t),
        "Friday September 25, 02:07 PM"
    );
}

#[test]
fn every_conversion() {
    let t = at(2026, 1, 4, 0, 5, 9);
    let u = Tz::UTC;
    assert_eq!(f("%C %y %j %u %w", &u, t), "20 26 004 7 0");
    assert_eq!(f("%D %F", &u, t), "01/04/26 2026-01-04");
    assert_eq!(f("%k|%l|%P|%I", &u, t), " 0|12|am|12");
    assert_eq!(f("%-m/%_d/%-H", &u, t), "1/ 4/0");
    assert_eq!(f("%s", &u, t), "1767485109");
    assert_eq!(f("%%|%n|%t", &u, t), "%|\n|\t");
    assert_eq!(f("%h %Z %z", &u, t), "Jan UTC +0000");
}

#[test]
fn west_of_utc_and_odd_offsets() {
    let ny = Tz::from_rule(parse_rule(b"EST5EDT,M3.2.0,M11.1.0").unwrap());
    assert_eq!(
        f("%H:%M %Z %z", &ny, at(2026, 1, 1, 3, 0, 0)),
        "22:00 EST -0500"
    );
    let india = Tz::from_rule(parse_rule(b"IST-5:30").unwrap());
    assert_eq!(f("%R %z", &india, at(2026, 1, 1, 0, 0, 0)), "05:30 +0530");
}

#[test]
fn unknown_and_cut_off_conversions_stand() {
    let u = Tz::UTC;
    assert_eq!(f("%Q %", &u, 0), "%Q %");
    assert_eq!(f("100%-", &u, 0), "100%-");
    let mut small = [0u8; 4];
    assert_eq!(format(&mut small, "%Y-%m", &u.local(0)), Err(Full));
}
