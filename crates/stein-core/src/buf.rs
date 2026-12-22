//! Fixed-size block pool over caller-supplied storage.
//!
//! Block generations follow [`crate::handle`], even free, odd held, retired at the top,
//! so a copied id that no longer holds its block can neither release it nor read or write
//! the next owner's bytes. Every accessor checks the generation, in release builds too.

use crate::handle::{RETIRED, settle};

/// Block index plus the generation it was acquired at. Plain data, fine to store in tables.
///
/// Like a [`crate::handle::Handle`] it carries no pool identity, so keep it with the pool
/// that issued it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BlockId {
    index: u32,
    generation: u32,
}

impl BlockId {
    /// Block index in the pool's storage. Stable while the id holds the block.
    pub fn index(&self) -> u32 {
        self.index
    }
}

/// Per-block cursors and generation. Live bytes are `[consumed, filled)`,
/// `consumed <= filled <= block_size`.
#[derive(Clone, Copy, Debug)]
pub struct BlockMeta {
    filled: u32,
    consumed: u32,
    generation: u32,
}

impl BlockMeta {
    /// Fill value for backing arrays.
    pub const EMPTY: BlockMeta = BlockMeta {
        filled: 0,
        consumed: 0,
        generation: 0,
    };
}

/// Why [`BlockPool::new`] refused its storage. Construction only, a built pool returns
/// [`BlockError`] instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BufError {
    /// `storage` does not split evenly into a positive number of non-empty blocks.
    BadStorage {
        /// Length of the byte storage.
        bytes: usize,
        /// Block count, the length of `meta`.
        blocks: usize,
    },
    /// `meta` and `free` differ in length.
    LengthMismatch {
        /// Length of the meta column.
        meta: usize,
        /// Length of the free stack column.
        free: usize,
    },
    /// More blocks than a `u32` index addresses. Carries the block count.
    TooManyBlocks(usize),
    /// Block size past the `u32` cursors. The pool as a whole may be larger. Carries the
    /// block size.
    BlockTooLarge(usize),
}

impl core::fmt::Display for BufError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            BufError::BadStorage { bytes, blocks } => write!(
                formatter,
                "{bytes} bytes do not split into {blocks} equal non-empty blocks"
            ),
            BufError::LengthMismatch { meta, free } => write!(
                formatter,
                "block columns differ in length, {meta} meta, {free} free"
            ),
            BufError::TooManyBlocks(count) => {
                write!(formatter, "{count} blocks exceed the u32 block index")
            }
            BufError::BlockTooLarge(size) => {
                write!(formatter, "block size {size} exceeds the u32 cursors")
            }
        }
    }
}

impl core::error::Error for BufError {}

/// Why an operation on a built [`BlockPool`] was refused. The pool is unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BlockError {
    /// No free block to acquire.
    Exhausted,
    /// The write does not fit, even after compaction.
    BlockFull,
    /// More bytes were consumed than the block holds.
    Overconsumed {
        /// Bytes asked to consume.
        requested: usize,
        /// Bytes the block holds.
        available: usize,
    },
    /// The id does not hold its block, because it was released, reacquired by another id
    /// or comes from another pool.
    NotHeld(BlockId),
}

impl core::fmt::Display for BlockError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            BlockError::Exhausted => formatter.write_str("no free block"),
            BlockError::BlockFull => formatter.write_str("write does not fit in the block"),
            BlockError::Overconsumed {
                requested,
                available,
            } => write!(formatter, "consumed {requested} of {available} bytes"),
            BlockError::NotHeld(id) => write!(
                formatter,
                "block {} is not held at generation {}",
                id.index, id.generation
            ),
        }
    }
}

impl core::error::Error for BlockError {}

/// Size of each of `blocks` equal blocks carved from `bytes`.
fn block_size(bytes: usize, blocks: usize) -> Result<usize, BufError> {
    if blocks == 0 || !bytes.is_multiple_of(blocks) || bytes / blocks == 0 {
        return Err(BufError::BadStorage { bytes, blocks });
    }
    let size = bytes / blocks;
    if size > u32::MAX as usize {
        return Err(BufError::BlockTooLarge(size));
    }
    Ok(size)
}

/// Equal blocks carved from caller storage, each with read and write cursors.
///
/// Each block is acquired a fixed number of times by design, about 2^31, then retires
/// for good like a [`crate::handle::Pool`] slot, so no [`BlockId`] is ever issued twice.
/// The pool lasts about `total_blocks() * 2^31` acquires. [`BlockPool::retired_blocks`]
/// tells a pool wearing out from an exhausted one. Retirement survives a rebuild on the
/// same `meta`.
pub struct BlockPool<'a> {
    storage: &'a mut [u8],
    meta: &'a mut [BlockMeta],
    /// Stack of free block indices. Live entries are `free[..free_len]`.
    free: &'a mut [u32],
    free_len: u32,
    retired: u32,
    block_size: usize,
}

impl<'a> BlockPool<'a> {
    /// Carve `storage` into `meta.len()` equal blocks. Length must be a multiple of the
    /// count and each block at most `u32::MAX` bytes.
    ///
    /// Generations in `meta` carry over, so ids from an earlier pool on the same `meta`
    /// cannot release here. Retired blocks stay retired.
    pub fn new(
        storage: &'a mut [u8],
        meta: &'a mut [BlockMeta],
        free: &'a mut [u32],
    ) -> Result<Self, BufError> {
        if meta.len() != free.len() {
            return Err(BufError::LengthMismatch {
                meta: meta.len(),
                free: free.len(),
            });
        }
        if meta.len() > u32::MAX as usize {
            return Err(BufError::TooManyBlocks(meta.len()));
        }
        let block_size = block_size(storage.len(), meta.len())?;
        // Reset cursors so reused storage cannot leak them. Pushed descending so block 0
        // is acquired first.
        let mut free_len = 0;
        for i in (0..meta.len()).rev() {
            let generation = settle(meta[i].generation);
            meta[i] = BlockMeta {
                filled: 0,
                consumed: 0,
                generation,
            };
            if generation != RETIRED {
                free[free_len] = i as u32;
                free_len += 1;
            }
        }
        let retired = (meta.len() - free_len) as u32;
        Ok(BlockPool {
            storage,
            meta,
            free,
            free_len: free_len as u32,
            retired,
            block_size,
        })
    }

    /// Bytes in each block, the most one block holds.
    pub fn block_size(&self) -> usize {
        self.block_size
    }
    /// Blocks [`BlockPool::acquire`] can still hand out, retired ones excluded.
    pub fn free_blocks(&self) -> usize {
        self.free_len as usize
    }
    /// Blocks in the storage, retired ones included.
    pub fn total_blocks(&self) -> usize {
        self.meta.len()
    }
    /// Blocks whose generations ran out. They are never acquired again.
    pub fn retired_blocks(&self) -> usize {
        self.retired as usize
    }

    /// Total bytes held, the memory ceiling.
    pub fn bytes(&self) -> usize {
        self.storage.len()
    }

    /// Take a free block with empty cursors. [`BlockError::Exhausted`] when none is free.
    pub fn acquire(&mut self) -> Result<BlockId, BlockError> {
        if self.free_len == 0 {
            return Err(BlockError::Exhausted);
        }
        self.free_len -= 1;
        let index = self.free[self.free_len as usize];
        let m = &mut self.meta[index as usize];
        // Free is even and below RETIRED, so odd and no overflow.
        let generation = m.generation + 1;
        *m = BlockMeta {
            filled: 0,
            consumed: 0,
            generation,
        };
        Ok(BlockId { index, generation })
    }

    /// Return a held block. Refuses an id that does not hold it, so a double release or a
    /// stale copy cannot hand one block to two owners.
    pub fn release(&mut self, id: BlockId) -> Result<(), BlockError> {
        let Some(meta) = self.meta.get_mut(id.index as usize) else {
            return Err(BlockError::NotHeld(id));
        };
        if id.generation & 1 == 0 || meta.generation != id.generation {
            return Err(BlockError::NotHeld(id));
        }
        // Held is odd and at most RETIRED - 1, so no overflow.
        let generation = id.generation + 1;
        *meta = BlockMeta {
            filled: 0,
            consumed: 0,
            generation,
        };
        if generation == RETIRED {
            self.retired += 1;
        } else {
            self.free[self.free_len as usize] = id.index;
            self.free_len += 1;
        }
        Ok(())
    }

    /// Cursors of the block `id` names, while `id` holds it. `None` for a released,
    /// reacquired or out of range id, so no accessor reaches another owner's bytes.
    fn held(&self, id: BlockId) -> Option<BlockMeta> {
        if id.generation & 1 == 0 {
            return None;
        }
        self.meta
            .get(id.index as usize)
            .copied()
            .filter(|meta| meta.generation == id.generation)
    }

    fn start(&self, id: BlockId) -> usize {
        id.index as usize * self.block_size
    }

    /// Written and not yet consumed bytes. `None` when `id` does not hold its block.
    pub fn data(&self, id: BlockId) -> Option<&[u8]> {
        let meta = self.held(id)?;
        let start = self.start(id);
        Some(&self.storage[start + meta.consumed as usize..start + meta.filled as usize])
    }

    /// Count of written and not yet consumed bytes. `None` when `id` does not hold its
    /// block.
    pub fn len(&self, id: BlockId) -> Option<usize> {
        self.held(id)
            .map(|meta| (meta.filled - meta.consumed) as usize)
    }

    /// Whether every written byte is consumed. `None` when `id` does not hold its block.
    pub fn is_empty(&self, id: BlockId) -> Option<bool> {
        self.len(id).map(|len| len == 0)
    }

    /// Bytes the next [`BlockPool::append`] takes, counting compaction. `None` when `id`
    /// does not hold its block.
    pub fn writable(&self, id: BlockId) -> Option<usize> {
        self.held(id)
            .map(|meta| self.block_size - (meta.filled - meta.consumed) as usize)
    }

    /// Append all of `bytes` or none, compacting first if needed.
    /// [`BlockError::NotHeld`] when `id` does not hold its block, [`BlockError::BlockFull`]
    /// when the bytes do not fit.
    pub fn append(&mut self, id: BlockId, bytes: &[u8]) -> Result<(), BlockError> {
        let meta = self.held(id).ok_or(BlockError::NotHeld(id))?;
        if bytes.len() > self.block_size - (meta.filled - meta.consumed) as usize {
            return Err(BlockError::BlockFull);
        }
        let index = id.index as usize;
        if (self.block_size - meta.filled as usize) < bytes.len() {
            self.compact(index);
        }
        let at = self.start(id) + self.meta[index].filled as usize;
        self.storage[at..at + bytes.len()].copy_from_slice(bytes);
        // Fits in u32, the block size does.
        self.meta[index].filled += bytes.len() as u32;
        Ok(())
    }

    /// Mark `count` bytes at the front as consumed, all or none.
    /// [`BlockError::NotHeld`] when `id` does not hold its block,
    /// [`BlockError::Overconsumed`] when it holds fewer bytes.
    pub fn consume(&mut self, id: BlockId, count: usize) -> Result<(), BlockError> {
        if id.generation & 1 == 0 {
            return Err(BlockError::NotHeld(id));
        }
        let Some(meta) = self
            .meta
            .get_mut(id.index as usize)
            .filter(|meta| meta.generation == id.generation)
        else {
            return Err(BlockError::NotHeld(id));
        };
        let available = (meta.filled - meta.consumed) as usize;
        if count > available {
            return Err(BlockError::Overconsumed {
                requested: count,
                available,
            });
        }
        // Fits in u32, the filled count does.
        meta.consumed += count as u32;
        if meta.consumed == meta.filled {
            meta.filled = 0;
            meta.consumed = 0;
        }
        Ok(())
    }

    /// Move block `i`'s live bytes to its front.
    fn compact(&mut self, i: usize) {
        let m = self.meta[i];
        if m.consumed == 0 {
            return;
        }
        let start = i * self.block_size;
        self.storage.copy_within(
            start + m.consumed as usize..start + m.filled as usize,
            start,
        );
        self.meta[i].filled = m.filled - m.consumed;
        self.meta[i].consumed = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stack backing storage.
    macro_rules! blocks {
        ($size:expr, $count:expr) => {{
            (
                [0u8; $size * $count],
                [BlockMeta::EMPTY; $count],
                [0u32; $count],
            )
        }};
    }

    #[test]
    fn acquire_release_roundtrip() {
        let (mut s, mut m, mut f) = blocks!(16, 2);
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        assert_eq!(p.free_blocks(), 2);
        let a = p.acquire().expect("free");
        assert_eq!(p.free_blocks(), 1);
        assert_eq!(p.release(a), Ok(()));
        assert_eq!(p.free_blocks(), 2);
    }

    #[test]
    fn block_size_is_derived_from_the_storage() {
        let (mut s, mut m, mut f) = blocks!(16, 4);
        let p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        assert_eq!(p.block_size(), 16);
        assert_eq!(p.total_blocks(), 4);
        assert_eq!(p.bytes(), 64);
    }

    #[test]
    fn exhaustion_is_reported_not_grown() {
        let (mut s, mut m, mut f) = blocks!(16, 1);
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        let _a = p.acquire().expect("free");
        assert_eq!(p.acquire(), Err(BlockError::Exhausted));
        assert_eq!(p.total_blocks(), 1, "must not grow");
    }

    #[test]
    fn append_and_consume() {
        let (mut s, mut m, mut f) = blocks!(8, 1);
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        let b = p.acquire().expect("free");
        p.append(b, b"hello").expect("fits");
        assert_eq!(p.data(b), Some(&b"hello"[..]));
        p.consume(b, 2).expect("held");
        assert_eq!(p.data(b), Some(&b"llo"[..]));
        assert_eq!(p.len(b), Some(3));
    }

    #[test]
    fn full_consume_resets_the_cursor() {
        let (mut s, mut m, mut f) = blocks!(8, 1);
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        let b = p.acquire().expect("free");
        p.append(b, b"abcd").expect("fits");
        p.consume(b, 4).expect("held");
        assert_eq!(p.is_empty(b), Some(true));
        assert_eq!(
            p.writable(b),
            Some(8),
            "fully consumed block is fully writable"
        );
    }

    #[test]
    fn compaction_reclaims_the_front() {
        let (mut s, mut m, mut f) = blocks!(8, 1);
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        let b = p.acquire().expect("free");
        p.append(b, b"abcdef").expect("fits");
        p.consume(b, 4).expect("held"); // live = "ef", 4 bytes dead at the front
        // 6 bytes would not fit after `filled` without compaction
        p.append(b, b"123456").expect("compaction makes room");
        assert_eq!(p.data(b), Some(&b"ef123456"[..]));
    }

    #[test]
    fn overfull_append_is_refused() {
        let (mut s, mut m, mut f) = blocks!(4, 1);
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        let b = p.acquire().expect("free");
        assert_eq!(p.append(b, b"toolong"), Err(BlockError::BlockFull));
        assert_eq!(
            p.is_empty(b),
            Some(true),
            "failed append must not partially write"
        );
    }

    #[test]
    fn released_block_is_clean() {
        let (mut s, mut m, mut f) = blocks!(8, 1);
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        let b = p.acquire().expect("free");
        p.append(b, b"dirty").expect("fits");
        assert_eq!(p.release(b), Ok(()));
        let c = p.acquire().expect("free");
        assert_eq!(
            p.is_empty(c),
            Some(true),
            "reused block must not carry old data"
        );
    }

    #[test]
    fn blocks_do_not_overlap() {
        let (mut s, mut m, mut f) = blocks!(4, 3);
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        let a = p.acquire().expect("free");
        let b = p.acquire().expect("free");
        let c = p.acquire().expect("free");
        p.append(a, b"aaaa").expect("fits");
        p.append(b, b"bbbb").expect("fits");
        p.append(c, b"cccc").expect("fits");
        assert_eq!(p.data(a), Some(&b"aaaa"[..]));
        assert_eq!(p.data(b), Some(&b"bbbb"[..]));
        assert_eq!(p.data(c), Some(&b"cccc"[..]));
    }

    #[test]
    fn reused_storage_starts_empty() {
        let (mut s, mut m, mut f) = blocks!(8, 1);
        {
            let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
            let b = p.acquire().expect("free");
            p.append(b, b"stale").expect("fits");
        }
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        assert_eq!(p.free_blocks(), 1, "every block is free again");
        let b = p.acquire().expect("free");
        assert_eq!(
            p.is_empty(b),
            Some(true),
            "a fresh pool must not inherit old cursors"
        );
    }

    #[test]
    fn ragged_storage_is_refused() {
        let mut s = [0u8; 10];
        let mut m = [BlockMeta::EMPTY; 4];
        let mut f = [0u32; 4];
        assert_eq!(
            BlockPool::new(&mut s, &mut m, &mut f).err(),
            Some(BufError::BadStorage {
                bytes: 10,
                blocks: 4
            })
        );
    }

    #[test]
    fn storage_smaller_than_the_block_count_is_refused() {
        let mut s = [0u8; 0];
        let mut m = [BlockMeta::EMPTY; 2];
        let mut f = [0u32; 2];
        assert_eq!(
            BlockPool::new(&mut s, &mut m, &mut f).err(),
            Some(BufError::BadStorage {
                bytes: 0,
                blocks: 2
            })
        );
    }

    #[test]
    fn mismatched_metadata_is_refused() {
        let mut s = [0u8; 16];
        let mut m = [BlockMeta::EMPTY; 2];
        let mut f = [0u32; 3];
        assert_eq!(
            BlockPool::new(&mut s, &mut m, &mut f).err(),
            Some(BufError::LengthMismatch { meta: 2, free: 3 })
        );
    }

    #[test]
    fn double_release_cannot_hand_out_one_block_twice() {
        let (mut s, mut m, mut f) = blocks!(8, 3);
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        let a = p.acquire().expect("free");
        let _b = p.acquire().expect("free");
        assert_eq!(p.release(a), Ok(()));
        assert_eq!(p.release(a), Err(BlockError::NotHeld(a)));
        assert_eq!(p.free_blocks(), 2, "the refused release pushed nothing");
        let x = p.acquire().expect("free");
        let y = p.acquire().expect("free");
        assert_ne!(x.index(), y.index(), "two owners of one block");
        assert_eq!(p.acquire(), Err(BlockError::Exhausted));
    }

    #[test]
    fn stale_copy_cannot_release_the_next_owner() {
        let (mut s, mut m, mut f) = blocks!(8, 2);
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        let a = p.acquire().expect("free");
        let stale = a;
        assert_eq!(p.release(a), Ok(()));
        let b = p.acquire().expect("free");
        assert_eq!(a.index(), b.index(), "setup: the block is reused");
        p.append(b, b"live").expect("fits");
        assert_eq!(p.release(stale), Err(BlockError::NotHeld(stale)));
        assert_eq!(p.data(b), Some(&b"live"[..]), "the owner lost its bytes");
        let c = p.acquire().expect("one block is free");
        assert_ne!(c.index(), b.index(), "two owners of one block");
        assert_eq!(p.release(b), Ok(()));
    }

    #[test]
    fn a_stale_id_cannot_read_or_write_the_next_owner() {
        let (mut s, mut m, mut f) = blocks!(8, 1);
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        let stale = p.acquire().expect("free");
        assert_eq!(p.release(stale), Ok(()));
        let owner = p.acquire().expect("free");
        assert_eq!(stale.index(), owner.index(), "setup: the block is reused");
        p.append(owner, b"live").expect("fits");

        assert_eq!(p.data(stale), None);
        assert_eq!(p.len(stale), None);
        assert_eq!(p.is_empty(stale), None);
        assert_eq!(p.writable(stale), None);
        assert_eq!(p.append(stale, b"x"), Err(BlockError::NotHeld(stale)));
        assert_eq!(p.consume(stale, 2), Err(BlockError::NotHeld(stale)));
        assert_eq!(
            p.data(owner),
            Some(&b"live"[..]),
            "the owner lost its bytes"
        );
        assert_eq!(p.writable(owner), Some(4));
    }

    #[test]
    fn an_id_from_a_larger_pool_is_refused_without_a_panic() {
        let (mut big_s, mut big_m, mut big_f) = blocks!(8, 4);
        let mut big = BlockPool::new(&mut big_s, &mut big_m, &mut big_f).expect("valid storage");
        let mut far = big.acquire().expect("free");
        while let Ok(next) = big.acquire() {
            far = next;
        }
        assert_eq!(far.index(), 3, "setup: past the small pool");

        let (mut s, mut m, mut f) = blocks!(8, 1);
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        assert_eq!(p.data(far), None);
        assert_eq!(p.len(far), None);
        assert_eq!(p.writable(far), None);
        assert_eq!(p.append(far, b"x"), Err(BlockError::NotHeld(far)));
        assert_eq!(p.consume(far, 1), Err(BlockError::NotHeld(far)));
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn blocks_beyond_the_u32_cursors_are_refused() {
        // Checked on sizes alone, nothing is allocated.
        let four_gib = u32::MAX as usize + 1;
        assert_eq!(
            block_size(four_gib, 1),
            Err(BufError::BlockTooLarge(four_gib)),
            "cursor would wrap"
        );
        assert_eq!(
            block_size(2 * four_gib, 2),
            Err(BufError::BlockTooLarge(four_gib))
        );
        // The total may exceed 4 GiB, each block may not.
        assert_eq!(block_size(2 * (four_gib - 1), 2), Ok(four_gib - 1));
        assert_eq!(block_size(4 * four_gib, 8), Ok(four_gib / 2));
    }

    #[test]
    fn rebuilt_pool_refuses_ids_from_its_last_life() {
        let (mut s, mut m, mut f) = blocks!(8, 2);
        let old = {
            let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
            p.acquire().expect("free")
        };
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        assert_eq!(p.free_blocks(), 2, "every block is free again");
        let b = p.acquire().expect("free");
        assert_eq!(old.index(), b.index(), "setup: the block is reused");
        assert_eq!(p.release(old), Err(BlockError::NotHeld(old)));
        assert_eq!(p.release(b), Ok(()));
    }

    #[test]
    fn exhausted_block_generation_retires_the_block() {
        let (mut s, mut m, mut f) = blocks!(8, 2);
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        // Block 0 is free with one held generation left.
        p.meta[0].generation = RETIRED - 2;
        let a = p.acquire().expect("free");
        assert_eq!((a.index(), a.generation), (0, RETIRED - 1));
        assert_eq!(p.release(a), Ok(()));
        assert_eq!(p.retired_blocks(), 1);
        assert_eq!(p.free_blocks(), 1, "a retired block left the free stack");
        let b = p.acquire().expect("block 1 is free");
        assert_eq!(b.index(), 1, "a retired block was reissued");
        assert_eq!(p.acquire(), Err(BlockError::Exhausted));
        assert_eq!(p.release(a), Err(BlockError::NotHeld(a)));
        assert_eq!(p.release(b), Ok(()));
        let p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        assert_eq!(
            (p.retired_blocks(), p.free_blocks()),
            (1, 1),
            "retirement survives"
        );
    }

    #[test]
    fn storage_and_block_errors_are_core_errors_with_messages() {
        use std::string::ToString;
        let storage: &dyn core::error::Error = &BufError::BadStorage {
            bytes: 10,
            blocks: 4,
        };
        assert_eq!(
            storage.to_string(),
            "10 bytes do not split into 4 equal non-empty blocks"
        );
        let (mut s, mut m, mut f) = blocks!(8, 1);
        let mut p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        let held = p.acquire().expect("free");
        let exhausted: BlockError = p.acquire().expect_err("one block, held");
        assert_eq!(exhausted, BlockError::Exhausted);
        let runtime: &dyn core::error::Error = &exhausted;
        assert_eq!(runtime.to_string(), "no free block");
        assert_eq!(p.release(held), Ok(()));
        assert_eq!(
            p.release(held).err().map(|error| error.to_string()),
            Some("block 0 is not held at generation 1".to_string())
        );
    }

    #[test]
    fn consume_past_available_is_refused_and_changes_nothing() {
        let (mut storage, mut meta, mut free) = blocks!(8, 1);
        let mut pool = BlockPool::new(&mut storage, &mut meta, &mut free).expect("valid storage");
        let block = pool.acquire().expect("free");
        pool.append(block, b"abc").expect("fits");
        for requested in [4, usize::MAX] {
            assert_eq!(
                pool.consume(block, requested),
                Err(BlockError::Overconsumed {
                    requested,
                    available: 3
                })
            );
            assert_eq!(pool.data(block), Some(&b"abc"[..]));
        }
        assert_eq!(pool.consume(block, 3), Ok(()));
        assert_eq!(pool.consume(block, 0), Ok(()));
        assert!(pool.consume(block, 1).is_err());
        assert_eq!(pool.writable(block), Some(8));
    }

    #[test]
    fn ceiling_is_statable() {
        let mut s = [0u8; 4096 * 10];
        let mut m = [BlockMeta::EMPTY; 10];
        let mut f = [0u32; 10];
        let p = BlockPool::new(&mut s, &mut m, &mut f).expect("valid storage");
        assert_eq!(p.bytes(), 40_960);
    }
}
