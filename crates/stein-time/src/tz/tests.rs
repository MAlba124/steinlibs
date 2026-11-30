use super::*;
use std::vec::Vec;

fn at(y: i64, mo: i64, d: i64, h: i64, mi: i64) -> i64 {
    days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60
}

#[test]
fn oslo_rule_switches_on_the_last_sundays() {
    let r = parse_rule(b"CET-1CEST,M3.5.0,M10.5.0/3").expect("rule");
    assert_eq!(r.std, 3600);
    assert_eq!(r.std_name.as_str(), "CET");
    assert_eq!(r.dst_name.as_str(), "CEST");
    // 2026: summer time from 29 March 01:00 UTC to 25 October 01:00 UTC.
    assert_eq!(r.offset_at(at(2026, 3, 29, 0, 59)), 3600);
    assert_eq!(r.offset_at(at(2026, 3, 29, 1, 0)), 7200);
    assert_eq!(r.offset_at(at(2026, 10, 25, 0, 59)), 7200);
    assert_eq!(r.offset_at(at(2026, 10, 25, 1, 0)), 3600);
    let summer = r.zone(at(2026, 7, 1, 0, 0));
    assert_eq!((summer.abbr, summer.dst), ("CEST", true));
    assert_eq!(r.zone(at(2026, 1, 10, 12, 0)).abbr, "CET");
}

#[test]
fn southern_rules_wrap_the_year() {
    // Sydney: summer from the first Sunday of October to the first of April.
    let r = parse_rule(b"AEST-10AEDT,M10.1.0,M4.1.0/3").expect("rule");
    assert_eq!(r.offset_at(at(2026, 1, 15, 0, 0)), 11 * 3600);
    assert_eq!(r.offset_at(at(2026, 7, 15, 0, 0)), 10 * 3600);
}

#[test]
fn rules_without_summer_time() {
    assert_eq!(parse_rule(b"UTC0").expect("rule").offset_at(0), 0);
    let r = parse_rule(b"<+0530>-5:30").expect("rule");
    assert_eq!(r.offset_at(0), 5 * 3600 + 1800);
    assert_eq!(r.zone(0).abbr, "+0530");
    assert_eq!(parse_rule(b"EST5").expect("rule").std, -5 * 3600);
    assert_eq!(parse_rule(b"5EST"), None);
}

/// A version 2 file with one transition and a rule after it.
fn tzif(rule: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    let head = |b: &mut Vec<u8>, time: u32, types: u32, chars: u32| {
        b.extend_from_slice(b"TZif2");
        b.extend_from_slice(&[0; 15]);
        for n in [0, 0, 0, time, types, chars] {
            b.extend_from_slice(&u32::to_be_bytes(n));
        }
    };
    let body = |b: &mut Vec<u8>, wide: bool| {
        if wide {
            b.extend_from_slice(&1_000_000i64.to_be_bytes());
        } else {
            b.extend_from_slice(&1_000_000i32.to_be_bytes());
        }
        b.push(1);
        for (off, dst, abbr) in [(1800i32, 0u8, 0u8), (3600, 1, 3)] {
            b.extend_from_slice(&off.to_be_bytes());
            b.extend_from_slice(&[dst, abbr]);
        }
        b.extend_from_slice(b"AB\0CD\0");
    };
    head(&mut b, 1, 2, 6);
    body(&mut b, false);
    head(&mut b, 1, 2, 6);
    body(&mut b, true);
    b.push(b'\n');
    b.extend_from_slice(rule);
    b.push(b'\n');
    b
}

#[test]
fn table_then_rule() {
    let bytes = tzif(b"CET-1CEST,M3.5.0,M10.5.0/3");
    let tz = Tz::parse(&bytes).expect("parse");
    assert_eq!(tz.offset_at(0), 1800);
    assert_eq!(tz.zone(0).abbr, "AB");
    assert_eq!(tz.offset_at(1_000_000 - 1), 1800);
    // In the table after its one transition would be type 1, but past the
    // last transition the rule decides.
    assert_eq!(tz.offset_at(at(2026, 7, 1, 0, 0)), 7200);
    assert_eq!(tz.zone(at(2026, 7, 1, 0, 0)).abbr, "CEST");
    assert_eq!(tz.offset_at(at(2026, 12, 1, 0, 0)), 3600);
}

#[test]
fn a_table_without_a_rule_keeps_its_last_type() {
    let bytes = tzif(b"");
    let tz = Tz::parse(&bytes).expect("parse");
    let z = tz.zone(2_000_000);
    assert_eq!((z.offset, z.dst, z.abbr), (3600, true, "CD"));
}

#[test]
fn local_breaks_the_instant_down() {
    let tz = Tz::from_rule(parse_rule(b"CET-1CEST,M3.5.0,M10.5.0/3").expect("rule"));
    let l = tz.local(at(2026, 7, 1, 22, 30));
    assert_eq!(
        (l.civil.day, l.civil.hour, l.civil.minute),
        (2, 0, 30),
        "past midnight local"
    );
    assert_eq!(l.zone.offset, 7200);
    let u = Tz::UTC.local(0);
    assert_eq!((u.civil.year, u.zone.offset, u.zone.abbr), (1970, 0, "UTC"));
}

#[test]
fn garbage_is_refused() {
    assert_eq!(Tz::parse(b"nope"), Err(TzError::Truncated));
    assert_eq!(Tz::parse(&[b'x'; 64]), Err(TzError::Magic));
    let mut cut = tzif(b"UTC0");
    cut.truncate(60);
    assert!(Tz::parse(&cut).is_err());
}

#[test]
fn the_system_zone_reads() {
    let Ok(b) = std::fs::read("/etc/localtime") else {
        return;
    };
    let tz = Tz::parse(&b).expect("system zone parses");
    let off = tz.offset_at(at(2026, 6, 1, 0, 0));
    assert!(off.abs() <= 14 * 3600);
}
