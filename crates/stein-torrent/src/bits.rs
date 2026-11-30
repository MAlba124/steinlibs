//! Bitfields in the wire's bit order: piece 0 is the high bit of byte 0.

/// Bytes a bitfield of `bits` needs.
#[inline]
pub const fn len_for(bits: u32) -> usize {
    (bits as usize).div_ceil(8)
}

#[inline]
pub fn get(bytes: &[u8], i: u32) -> bool {
    bytes
        .get(i as usize / 8)
        .is_some_and(|b| b & (0x80 >> (i % 8)) != 0)
}

#[inline]
pub fn set(bytes: &mut [u8], i: u32) {
    if let Some(b) = bytes.get_mut(i as usize / 8) {
        *b |= 0x80 >> (i % 8);
    }
}

#[inline]
pub fn clear(bytes: &mut [u8], i: u32) {
    if let Some(b) = bytes.get_mut(i as usize / 8) {
        *b &= !(0x80 >> (i % 8));
    }
}

pub fn count(bytes: &[u8]) -> u32 {
    bytes.iter().map(|b| b.count_ones()).sum()
}

/// Whether the bits past `n` are all zero, which the wire requires of a
/// bitfield and which a peer setting them is either buggy or probing.
pub fn spare_clear(bytes: &[u8], n: u32) -> bool {
    let spare = (bytes.len() * 8) as u32 - n;
    if spare == 0 {
        return true;
    }
    let mask = (1u8 << spare) - 1;
    bytes.last().is_none_or(|b| b & mask == 0)
}

/// Whether `theirs` has a bit `ours` lacks, which is what interest means.
pub fn any_missing(theirs: &[u8], ours: &[u8]) -> bool {
    theirs.iter().zip(ours).any(|(t, o)| t & !o != 0)
}

#[cfg(test)]
mod tests;
