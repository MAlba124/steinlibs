//! The system zone against GNU date, skipped where either is missing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::Command;

use stein_time::{Tz, days_from_civil, format};

const FMT: &str = "%Y-%m-%d %H:%M:%S %Z %z %a %A %b %B %e %j %u %w %I %p %k %l %y %C";

/// What `date` prints for each instant, one per line.
fn date(ts: &[i64]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for t in ts {
        let o = Command::new("date")
            .env_remove("TZ")
            .env("LC_ALL", "C")
            .arg("-d")
            .arg(format!("@{t}"))
            .arg(format!("+{FMT}"))
            .output()
            .ok()?;
        out.push(String::from_utf8(o.stdout).ok()?.trim_end().to_string());
    }
    Some(out)
}

#[test]
fn the_system_zone_agrees_with_date() {
    let Ok(bytes) = std::fs::read("/etc/localtime") else {
        return;
    };
    let tz = Tz::parse(&bytes).expect("parse");
    let day = |y, m, d| days_from_civil(y, m, d) * 86_400;
    let mut ts = vec![
        0,
        1_000_000_000,
        1_790_000_000,
        2_147_483_647,
        2_200_000_000,
    ];
    // Either side of every hour boundary across 2026's switches, whichever
    // hemisphere the zone is in.
    for (y, m, d) in [
        (2026, 3, 29),
        (2026, 10, 25),
        (2026, 3, 8),
        (2026, 11, 1),
        (2026, 4, 5),
        (2026, 10, 4),
    ] {
        for h in 0..6 {
            ts.push(day(y, m, d) + h * 3600 - 1);
            ts.push(day(y, m, d) + h * 3600);
        }
    }
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    for _ in 0..400 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        ts.push((x % 2_208_988_800) as i64);
    }
    let Some(want) = date(&ts) else {
        eprintln!("no date, skipped");
        return;
    };
    let mut buf = [0u8; 256];
    for (t, want) in ts.iter().zip(&want) {
        let n = format(&mut buf, FMT, &tz.local(*t)).unwrap();
        let got = std::str::from_utf8(&buf[..n]).unwrap();
        assert_eq!(got, want, "at {t}");
    }
    eprintln!("{} instants agree with date", ts.len());
}
