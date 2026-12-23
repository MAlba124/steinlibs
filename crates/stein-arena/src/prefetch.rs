//! CPU prefetch hint for a table slot.

/// Prefetch the cache line of `slice[index]`. Any index is fine, the hint cannot fault.
#[inline(always)]
pub fn prefetch<T>(slice: &[T], index: usize) {
    let ptr = slice.as_ptr().wrapping_add(index).cast::<i8>();
    #[cfg(target_arch = "x86_64")]
    // SAFETY: a hint, touches no memory and never faults. SSE is x86_64 baseline.
    unsafe {
        core::arch::x86_64::_mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(ptr);
    }
    // Miri has no inline asm.
    #[cfg(all(not(miri), target_arch = "aarch64"))]
    // SAFETY: PRFM is a hint, touches no memory or flags and never faults.
    unsafe {
        core::arch::asm!(
            "prfm pldl1keep, [{ptr}]",
            ptr = in(reg) ptr,
            options(nostack, preserves_flags, readonly),
        );
    }
    #[cfg(not(any(target_arch = "x86_64", all(not(miri), target_arch = "aarch64"))))]
    let _ = ptr;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only that no index faults. The hint itself has no visible effect.
    #[test]
    fn any_index_is_safe() {
        let values = vec![7u32; 1000];
        prefetch(&values, 0);
        prefetch(&values, 999);
        prefetch(&values, 1000);
        prefetch(&values, usize::MAX);
        prefetch::<u64>(&[], 5);
        prefetch(&[(); 4], usize::MAX);
        assert_eq!(values[999], 7);
    }
}
