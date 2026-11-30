//! Time zones: a TZif table read in place, and the POSIX rule after it.

use core::fmt;

use crate::civil::{Civil, days_from_civil, days_in_month};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TzError {
    Magic,
    Truncated,
}

impl fmt::Display for TzError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Magic => f.write_str("not a TZif file"),
            Self::Truncated => f.write_str("TZif file cut short"),
        }
    }
}

/// When a rule switches: month, week (5 is last), weekday (0 is Sunday),
/// and seconds after local midnight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Switch {
    pub month: u8,
    pub week: u8,
    pub weekday: u8,
    pub secs: i32,
}

/// A zone abbreviation held inline, `CEST` or `+0530`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Abbr {
    bytes: [u8; 15],
    len: u8,
}

impl Abbr {
    pub const EMPTY: Abbr = Abbr {
        bytes: [0; 15],
        len: 0,
    };

    fn new(b: &[u8]) -> Abbr {
        let mut a = Abbr::EMPTY;
        let n = b.len().min(a.bytes.len());
        a.bytes[..n].copy_from_slice(&b[..n]);
        a.len = n as u8;
        a
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or("")
    }
}

/// A POSIX TZ rule, `CET-1CEST,M3.5.0,M10.5.0/3`. Offsets are seconds east
/// of UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    pub std: i32,
    pub std_name: Abbr,
    pub dst: Option<(i32, Switch, Switch)>,
    pub dst_name: Abbr,
}

/// What is in effect at an instant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Zone<'z> {
    /// Seconds east of UTC.
    pub offset: i32,
    pub dst: bool,
    pub abbr: &'z str,
}

/// An instant as it reads in a zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Local<'z> {
    /// Seconds since the epoch, UTC.
    pub t: i64,
    pub civil: Civil,
    pub zone: Zone<'z>,
}

/// A zone. Borrows the TZif bytes it was parsed from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tz<'a> {
    /// Transition instants, big endian, 4 or 8 bytes each, ascending.
    times: &'a [u8],
    /// The type index in effect from each transition.
    idx: &'a [u8],
    /// Six bytes per type: offset, dst flag, abbreviation index.
    types: &'a [u8],
    chars: &'a [u8],
    wide: bool,
    rule: Option<Rule>,
}

impl Tz<'static> {
    /// UTC everywhere.
    pub const UTC: Tz<'static> = Tz {
        times: &[],
        idx: &[],
        types: &[],
        chars: &[],
        wide: true,
        rule: None,
    };
}

impl<'a> Tz<'a> {
    /// Read a TZif file, version 1 to 4. Version 2 on carries 64-bit times
    /// and the rule for everything after its table.
    pub fn parse(b: &'a [u8]) -> Result<Tz<'a>, TzError> {
        let h = header(b, 0)?;
        if h.version == 0 {
            return tables(b, 44, &h, false, None);
        }
        let at = 44 + h.data_len(4);
        let h2 = header(b, at)?;
        let body = at + 44;
        let end = body + h2.data_len(8);
        let rule = b
            .get(end..)
            .and_then(|f| f.strip_prefix(b"\n"))
            .and_then(|f| f.split(|c| *c == b'\n').next())
            .and_then(parse_rule);
        tables(b, body, &h2, true, rule)
    }

    /// A zone from a POSIX rule alone, such as `$TZ`.
    pub fn from_rule(rule: Rule) -> Tz<'static> {
        Tz {
            rule: Some(rule),
            ..Tz::UTC
        }
    }

    fn transitions(&self) -> usize {
        self.idx.len()
    }

    fn time(&self, i: usize) -> i64 {
        let w = if self.wide { 8 } else { 4 };
        let Some(t) = self.times.get(i * w..i * w + w) else {
            return i64::MAX;
        };
        match t {
            [a, b, c, d, e, f, g, h] => i64::from_be_bytes([*a, *b, *c, *d, *e, *f, *g, *h]),
            [a, b, c, d] => i64::from(i32::from_be_bytes([*a, *b, *c, *d])),
            _ => i64::MAX,
        }
    }

    /// Type `i`: offset, dst, abbreviation.
    fn kind(&self, i: usize) -> Zone<'a> {
        let Some(t) = self.types.get(i * 6..i * 6 + 6) else {
            return Zone {
                offset: 0,
                dst: false,
                abbr: "UTC",
            };
        };
        let abbr = self.chars.get(usize::from(t[5])..).unwrap_or(&[]);
        let abbr = abbr.split(|&c| c == 0).next().unwrap_or(&[]);
        Zone {
            offset: i32::from_be_bytes([t[0], t[1], t[2], t[3]]),
            dst: t[4] != 0,
            abbr: core::str::from_utf8(abbr).unwrap_or(""),
        }
    }

    /// What is in effect at `t`.
    pub fn zone(&self, t: i64) -> Zone<'_> {
        let n = self.transitions();
        let past = n == 0 || t >= self.time(n - 1);
        if past && let Some(r) = self.rule.as_ref() {
            return r.zone(t);
        }
        // The count of transitions at or before `t`, by binary search
        // over the table as written.
        let (mut lo, mut hi) = (0, n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.time(mid) <= t {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        match lo {
            0 => self.kind(0),
            k => self.kind(usize::from(self.idx[k - 1])),
        }
    }

    /// Seconds east of UTC in effect at `t`.
    pub fn offset_at(&self, t: i64) -> i32 {
        self.zone(t).offset
    }

    /// `t` as it reads here.
    pub fn local(&self, t: i64) -> Local<'_> {
        let zone = self.zone(t);
        Local {
            t,
            civil: Civil::of(t + i64::from(zone.offset)),
            zone,
        }
    }
}

struct Header {
    version: u8,
    isut: usize,
    isstd: usize,
    leap: usize,
    time: usize,
    types: usize,
    chars: usize,
}

impl Header {
    fn data_len(&self, time_size: usize) -> usize {
        self.time * time_size
            + self.time
            + self.types * 6
            + self.chars
            + self.leap * (time_size + 4)
            + self.isstd
            + self.isut
    }
}

fn header(b: &[u8], at: usize) -> Result<Header, TzError> {
    let h = b.get(at..at + 44).ok_or(TzError::Truncated)?;
    if &h[..4] != b"TZif" {
        return Err(TzError::Magic);
    }
    let n = |i: usize| {
        u32::from_be_bytes([h[20 + i * 4], h[21 + i * 4], h[22 + i * 4], h[23 + i * 4]]) as usize
    };
    Ok(Header {
        version: h[4].saturating_sub(b'0'),
        isut: n(0),
        isstd: n(1),
        leap: n(2),
        time: n(3),
        types: n(4),
        chars: n(5),
    })
}

fn tables<'a>(
    b: &'a [u8],
    at: usize,
    h: &Header,
    wide: bool,
    rule: Option<Rule>,
) -> Result<Tz<'a>, TzError> {
    let size = if wide { 8 } else { 4 };
    let mut cut = at;
    let mut take = |n: usize| -> Result<&'a [u8], TzError> {
        let s = b.get(cut..cut + n).ok_or(TzError::Truncated)?;
        cut += n;
        Ok(s)
    };
    let times = take(h.time * size)?;
    let idx = take(h.time)?;
    let types = take(h.types * 6)?;
    let chars = take(h.chars)?;
    Ok(Tz {
        times,
        idx,
        types,
        chars,
        wide,
        rule,
    })
}

/// A POSIX TZ string such as `CET-1CEST,M3.5.0,M10.5.0/3`.
pub fn parse_rule(s: &[u8]) -> Option<Rule> {
    let mut p = Parser { s, at: 0 };
    let std_name = p.name()?;
    let std = -p.offset()?;
    let mut rule = Rule {
        std,
        std_name,
        dst: None,
        dst_name: Abbr::EMPTY,
    };
    if p.at == s.len() {
        return Some(rule);
    }
    rule.dst_name = p.name()?;
    let dst = match p.peek() {
        Some(b',') | None => std + 3600,
        _ => -p.offset()?,
    };
    if !p.eat(b',') {
        return Some(rule);
    }
    let start = p.switch();
    let ok = p.eat(b',');
    let end = p.switch();
    if let (Some(a), true, Some(b)) = (start, ok, end) {
        rule.dst = Some((dst, a, b));
    }
    Some(rule)
}

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.at).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        let hit = self.peek() == Some(c);
        self.at += usize::from(hit);
        hit
    }

    /// `CET` or `<+03>`.
    fn name(&mut self) -> Option<Abbr> {
        if self.eat(b'<') {
            let start = self.at;
            while self.peek()? != b'>' {
                self.at += 1;
            }
            self.at += 1;
            return Some(Abbr::new(&self.s[start..self.at - 1]));
        }
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
            self.at += 1;
        }
        (self.at > start).then(|| Abbr::new(&self.s[start..self.at]))
    }

    fn number(&mut self) -> Option<i32> {
        let start = self.at;
        let mut v = 0i32;
        while let Some(c) = self.peek().filter(u8::is_ascii_digit) {
            v = v.checked_mul(10)?.checked_add(i32::from(c - b'0'))?;
            self.at += 1;
        }
        (self.at > start).then_some(v)
    }

    /// `[+-]hh[:mm[:ss]]` in seconds, as written: west is positive.
    fn offset(&mut self) -> Option<i32> {
        let sign = if self.eat(b'-') {
            -1
        } else {
            self.eat(b'+');
            1
        };
        Some(sign * self.hms()?)
    }

    fn hms(&mut self) -> Option<i32> {
        let mut v = self.number()? * 3600;
        if self.eat(b':') {
            v += self.number()? * 60;
            if self.eat(b':') {
                v += self.number()?;
            }
        }
        Some(v)
    }

    fn switch(&mut self) -> Option<Switch> {
        if !self.eat(b'M') {
            return None;
        }
        let month = self.number()? as u8;
        self.eat(b'.').then_some(())?;
        let week = self.number()? as u8;
        self.eat(b'.').then_some(())?;
        let weekday = self.number()? as u8;
        let secs = if self.eat(b'/') {
            let neg = self.eat(b'-');
            let v = self.hms()?;
            if neg { -v } else { v }
        } else {
            7200
        };
        Some(Switch {
            month,
            week,
            weekday,
            secs,
        })
    }
}

impl Rule {
    pub fn offset_at(&self, t: i64) -> i32 {
        self.zone(t).offset
    }

    pub fn zone(&self, t: i64) -> Zone<'_> {
        let std = Zone {
            offset: self.std,
            dst: false,
            abbr: self.std_name.as_str(),
        };
        let Some((dst, start, end)) = self.dst else {
            return std;
        };
        let year = Civil::of(t + i64::from(self.std)).year;
        let on = switch_utc(year, start, self.std);
        let off = switch_utc(year, end, dst);
        let in_dst = if on < off {
            t >= on && t < off
        } else {
            t >= on || t < off
        };
        match in_dst {
            true => Zone {
                offset: dst,
                dst: true,
                abbr: self.dst_name.as_str(),
            },
            false => std,
        }
    }
}

/// The UTC instant of `s` in `year`, read in a zone `offset` east.
fn switch_utc(year: i64, s: Switch, offset: i32) -> i64 {
    let m = i64::from(s.month.clamp(1, 12));
    let first = days_from_civil(year, m, 1);
    let first_wd = (first + 4).rem_euclid(7);
    let mut day =
        1 + (i64::from(s.weekday) - first_wd).rem_euclid(7) + (i64::from(s.week.max(1)) - 1) * 7;
    let dim = days_in_month(year, m);
    while day > dim {
        day -= 7;
    }
    (first + day - 1) * 86_400 + i64::from(s.secs) - i64::from(offset)
}

#[cfg(test)]
mod tests;
