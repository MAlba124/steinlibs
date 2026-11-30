//! strftime's common subset, in English, into a caller's buffer.
//!
//! `%a %A %b %h %B %C %d %D %e %F %H %I %j %k %l %m %M %n %p %P %R %s %S
//! %t %T %u %w %y %Y %z %Z %%`, with GNU's `-` (no padding) and `_` (pad
//! with spaces) flags. Anything else is written as it stands.

use crate::tz::Local;

const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The output buffer is full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Full;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pad {
    Zero,
    Space,
    None,
}

struct Out<'b> {
    buf: &'b mut [u8],
    n: usize,
}

impl Out<'_> {
    fn put(&mut self, b: &[u8]) -> Result<(), Full> {
        let dst = self.buf.get_mut(self.n..self.n + b.len()).ok_or(Full)?;
        dst.copy_from_slice(b);
        self.n += b.len();
        Ok(())
    }

    /// `v` in at least `width` digits, padded as asked.
    fn num(&mut self, v: i64, width: usize, pad: Pad) -> Result<(), Full> {
        let mut digits = [0u8; 20];
        let mut i = digits.len();
        let mut m = v.unsigned_abs();
        loop {
            i -= 1;
            digits[i] = b'0' + (m % 10) as u8;
            m /= 10;
            if m == 0 {
                break;
            }
        }
        if v < 0 {
            self.put(b"-")?;
        }
        let len = digits.len() - i;
        let fill: &[u8] = match pad {
            Pad::Zero => b"0",
            Pad::Space => b" ",
            Pad::None => b"",
        };
        for _ in len..width {
            self.put(fill)?;
        }
        self.put(&digits[i..])
    }
}

/// Write `l` as `fmt` says into `out`, returning how many bytes.
pub fn format(out: &mut [u8], fmt: &str, l: &Local<'_>) -> Result<usize, Full> {
    let mut o = Out { buf: out, n: 0 };
    let b = fmt.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let plain = b[i..]
            .iter()
            .position(|&c| c == b'%')
            .unwrap_or(b.len() - i);
        o.put(&b[i..i + plain])?;
        i += plain;
        if i >= b.len() {
            break;
        }
        // A '%' with a flag and a conversion, or whatever of it is there.
        let (pad, at) = match b.get(i + 1) {
            Some(b'-') => (Some(Pad::None), i + 2),
            Some(b'_') => (Some(Pad::Space), i + 2),
            _ => (None, i + 1),
        };
        let Some(&c) = b.get(at) else {
            o.put(&b[i..])?;
            break;
        };
        if !conversion(&mut o, c, pad, l)? {
            o.put(&b[i..=at])?;
        }
        i = at + 1;
    }
    Ok(o.n)
}

/// One conversion. False for a letter this does not know.
fn conversion(o: &mut Out<'_>, c: u8, pad: Option<Pad>, l: &Local<'_>) -> Result<bool, Full> {
    let t = &l.civil;
    let zero = pad.unwrap_or(Pad::Zero);
    let space = pad.unwrap_or(Pad::Space);
    let hour12 = match t.hour % 12 {
        0 => 12,
        h => h,
    };
    let month = MONTHS[usize::from(t.month.clamp(1, 12)) - 1];
    let day = DAYS[usize::from(t.weekday % 7)];
    match c {
        b'a' => o.put(&day.as_bytes()[..3])?,
        b'A' => o.put(day.as_bytes())?,
        b'b' | b'h' => o.put(&month.as_bytes()[..3])?,
        b'B' => o.put(month.as_bytes())?,
        b'C' => o.num(t.year.div_euclid(100), 2, zero)?,
        b'd' => o.num(i64::from(t.day), 2, zero)?,
        b'e' => o.num(i64::from(t.day), 2, space)?,
        b'H' => o.num(i64::from(t.hour), 2, zero)?,
        b'I' => o.num(i64::from(hour12), 2, zero)?,
        b'j' => o.num(i64::from(t.yday) + 1, 3, zero)?,
        b'k' => o.num(i64::from(t.hour), 2, space)?,
        b'l' => o.num(i64::from(hour12), 2, space)?,
        b'm' => o.num(i64::from(t.month), 2, zero)?,
        b'M' => o.num(i64::from(t.minute), 2, zero)?,
        b'S' => o.num(i64::from(t.second), 2, zero)?,
        b'n' => o.put(b"\n")?,
        b't' => o.put(b"\t")?,
        b'p' => o.put(if t.hour < 12 { b"AM" } else { b"PM" })?,
        b'P' => o.put(if t.hour < 12 { b"am" } else { b"pm" })?,
        b's' => o.num(l.t, 1, Pad::None)?,
        b'u' => o.num(
            i64::from(if t.weekday == 0 { 7 } else { t.weekday }),
            1,
            zero,
        )?,
        b'w' => o.num(i64::from(t.weekday), 1, zero)?,
        b'y' => o.num(t.year.rem_euclid(100), 2, zero)?,
        b'Y' => o.num(t.year, 1, Pad::None)?,
        b'z' => zone(o, l.zone.offset)?,
        b'Z' => o.put(l.zone.abbr.as_bytes())?,
        b'%' => o.put(b"%")?,
        b'R' | b'T' | b'D' | b'F' => composite(o, c, l)?,
        _ => return Ok(false),
    }
    Ok(true)
}

fn composite(o: &mut Out<'_>, c: u8, l: &Local<'_>) -> Result<(), Full> {
    let parts: &[u8] = match c {
        b'R' => b"H:M",
        b'T' => b"H:M:S",
        b'D' => b"m/d/y",
        _ => b"Y-m-d",
    };
    for &p in parts {
        match p {
            b':' | b'/' | b'-' => o.put(&[p])?,
            _ => {
                conversion(o, p, None, l)?;
            }
        }
    }
    Ok(())
}

/// `+hhmm`.
fn zone(o: &mut Out<'_>, offset: i32) -> Result<(), Full> {
    o.put(if offset < 0 { b"-" } else { b"+" })?;
    let a = i64::from(offset.unsigned_abs());
    o.num(a / 3600, 2, Pad::Zero)?;
    o.num(a % 3600 / 60, 2, Pad::Zero)
}

#[cfg(test)]
mod tests;
