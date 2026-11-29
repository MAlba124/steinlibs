//! Images of their own, one RGBA buffer and one GPU texture each.
//!
//! ```text
//! create(size, rgba) ──► ImageId ──► Quad::picture ──► paint.rs samples the buffer
//!                                                   └► gpu.rs uploads it once, samples its slot
//! free(id) ──► buffer dropped, id stale ──► gpu.rs destroys the texture after the frame in flight
//! ```
//!
//! The table is flat: per slot a generation, a size and the pixels, with a
//! free list. It is what the software painter reads and what the GPU
//! painter mirrors. The GPU side compares ids slot by slot each frame, so a
//! frame where nothing was created or freed uploads nothing, and a new
//! image uploads exactly its own bytes. Images never change in place; make
//! a new one and free the old.
//!
//! Every image has a full mip chain, each mip the one above halved by the
//! rule a linear blit follows (`halve`). The GPU painter uploads only
//! the first mip and blits the rest on the GPU. The software painter asks
//! [`ImageTable::mip`], which builds the chain on the CPU the first time,
//! so a table only ever painted on the GPU never holds it.
//!
//! Counts and bytes are capped when the table is made, and every refusal is
//! an [`ImageError`]. An image costs its whole chain, [`chain_bytes`], about
//! 4/3 of its pixels: what its texture takes on the GPU, and what the CPU
//! holds once the software painter drew it.

use core::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use stein_gpu::{mip_levels, mip_size};

pub use stein_ui::draw::ImageId;

/// Most images any table holds. The GPU painter reserves a texture slot and
/// a heap for each.
pub const MAX_IMAGES: u32 = 1024;

/// Longest side an image may have, the texture size every Vulkan device
/// supports.
pub const MAX_SIDE: u32 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageError {
    /// Zero width or height.
    Empty,
    /// A side past [`MAX_SIDE`].
    TooLarge { size: [u32; 2] },
    /// Fewer bytes than width times height times 4.
    ShortPixels { need: usize, got: usize },
    /// Every slot holds an image.
    Full { max: u32 },
    /// The pixels would take the table past its byte budget.
    OverBudget { need: u64, free: u64 },
    /// The id names no live image.
    Stale(ImageId),
}

impl fmt::Display for ImageError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(out, "image with no pixels"),
            Self::TooLarge { size } => {
                write!(out, "image of {} by {} past {MAX_SIDE}", size[0], size[1])
            }
            Self::ShortPixels { need, got } => write!(out, "image needs {need} bytes, given {got}"),
            Self::Full { max } => write!(out, "image table full at {max} images"),
            Self::OverBudget { need, free } => {
                write!(out, "image needs {need} bytes, {free} left in budget")
            }
            Self::Stale(id) => write!(out, "no image {:#x}", id.0),
        }
    }
}

impl std::error::Error for ImageError {}

/// One live image, straight alpha RGBA8, row major, no padding.
#[derive(Clone, Copy, Debug)]
pub struct Image<'a> {
    pub size: [u32; 2],
    pub pixels: &'a [u8],
}

/// Table tags, so the GPU mirror notices being handed another table.
static NEXT_TAG: AtomicU64 = AtomicU64::new(1);

pub struct ImageTable {
    max_images: u32,
    max_bytes: u64,
    bytes: u64,
    /// Set on the first create, 0 for a table that never held anything.
    tag: u64,
    generations: Vec<u16>,
    /// `[0, 0]` for a free slot.
    sizes: Vec<[u32; 2]>,
    pixels: Vec<Vec<u8>>,
    /// Mips 1.. packed after one another, built on first ask.
    mips: Vec<OnceLock<Vec<u8>>>,
    free: Vec<u32>,
}

/// A table that holds nothing, what [`crate::Images::NONE`] points at.
pub static NO_IMAGES: ImageTable = ImageTable::new(0, 0);

impl ImageTable {
    /// At most `max_images` images, clamped to [`MAX_IMAGES`], of at most
    /// `max_bytes` pixel bytes together. Allocates nothing until used.
    pub const fn new(max_images: u32, max_bytes: u64) -> ImageTable {
        ImageTable {
            max_images: if max_images < MAX_IMAGES {
                max_images
            } else {
                MAX_IMAGES
            },
            max_bytes,
            bytes: 0,
            tag: 0,
            generations: Vec::new(),
            sizes: Vec::new(),
            pixels: Vec::new(),
            mips: Vec::new(),
            free: Vec::new(),
        }
    }

    /// Copy `rgba`, straight alpha, `size[0] * size[1] * 4` bytes, into a
    /// new image. It costs [`chain_bytes`] of the budget.
    pub fn create(&mut self, size: [u32; 2], rgba: &[u8]) -> Result<ImageId, ImageError> {
        let need = self.admit(size, 4, rgba.len())?;
        Ok(self.insert(size, rgba[..need].to_vec()))
    }

    /// [`ImageTable::create`] from opaque RGB, `size[0] * size[1] * 3`
    /// bytes, what JPEG decoders give, expanded to RGBA straight into the
    /// table. Optimized with the shell even in a debug build of the caller.
    pub fn create_rgb(&mut self, size: [u32; 2], rgb: &[u8]) -> Result<ImageId, ImageError> {
        let need = self.admit(size, 3, rgb.len())?;
        let mut pixels = vec![0u8; need / 3 * 4];
        let (source, _) = rgb[..need].as_chunks::<3>();
        let (target, _) = pixels.as_chunks_mut::<4>();
        for (texel, &[red, green, blue]) in target.iter_mut().zip(source) {
            *texel = [red, green, blue, 255];
        }
        Ok(self.insert(size, pixels))
    }

    /// Every refusal of a new image of `size` from `got` bytes of
    /// `channels` a texel, else the bytes it reads.
    fn admit(&self, size: [u32; 2], channels: usize, got: usize) -> Result<usize, ImageError> {
        let [width, height] = size;
        if width == 0 || height == 0 {
            return Err(ImageError::Empty);
        }
        if width > MAX_SIDE || height > MAX_SIDE {
            return Err(ImageError::TooLarge { size });
        }
        let need = width as usize * height as usize * channels;
        if got < need {
            return Err(ImageError::ShortPixels { need, got });
        }
        let cost = chain_bytes(size);
        let free = self.max_bytes - self.bytes;
        if cost > free {
            return Err(ImageError::OverBudget { need: cost, free });
        }
        if self.free.is_empty() && self.sizes.len() as u32 >= self.max_images {
            return Err(ImageError::Full {
                max: self.max_images,
            });
        }
        Ok(need)
    }

    /// Store admitted RGBA `pixels` in a free or new slot.
    fn insert(&mut self, size: [u32; 2], pixels: Vec<u8>) -> ImageId {
        let index = match self.free.pop() {
            Some(index) => index,
            None => {
                self.generations.push(1);
                self.sizes.push([0, 0]);
                self.pixels.push(Vec::new());
                self.mips.push(OnceLock::new());
                self.sizes.len() as u32 - 1
            }
        };
        if self.tag == 0 {
            self.tag = NEXT_TAG.fetch_add(1, Ordering::Relaxed);
        }
        let slot = index as usize;
        self.sizes[slot] = size;
        self.pixels[slot] = pixels;
        self.mips[slot] = OnceLock::new();
        self.bytes += chain_bytes(size);
        ImageId::new(index as u16, self.generations[slot])
    }

    /// Drop an image. Its id goes stale at once, so quads still naming it
    /// draw nothing; the GPU texture goes once no frame in flight reads it.
    pub fn free(&mut self, id: ImageId) -> Result<(), ImageError> {
        let slot = self.live(id).ok_or(ImageError::Stale(id))?;
        self.bytes -= chain_bytes(self.sizes[slot]);
        self.sizes[slot] = [0, 0];
        self.pixels[slot] = Vec::new();
        self.mips[slot] = OnceLock::new();
        // Never 0, so a live id is never ImageId::NONE
        self.generations[slot] = match self.generations[slot].wrapping_add(1) {
            0 => 1,
            next => next,
        };
        self.free.push(slot as u32);
        Ok(())
    }

    pub fn get(&self, id: ImageId) -> Option<Image<'_>> {
        let slot = self.live(id)?;
        Some(Image {
            size: self.sizes[slot],
            pixels: &self.pixels[slot],
        })
    }

    /// Mip `level` of an image, the last one past the end of its chain.
    /// Mip 0 is [`ImageTable::get`]. The first ask for any other builds
    /// the whole chain on the CPU, see the module notes.
    pub fn mip(&self, id: ImageId, level: u8) -> Option<Image<'_>> {
        let slot = self.live(id)?;
        let full = [self.sizes[slot][0], self.sizes[slot][1], 1];
        let base = &self.pixels[slot];
        let level = level.min(mip_levels(full) - 1);
        if level == 0 {
            return Some(Image {
                size: self.sizes[slot],
                pixels: base,
            });
        }
        let chain = self.mips[slot].get_or_init(|| build_chain(full, base));
        let offset: usize = (1..level).map(|above| mip_len(full, above)).sum();
        let [width, height, _] = mip_size(full, level);
        Some(Image {
            size: [width, height],
            pixels: chain.get(offset..offset + mip_len(full, level))?,
        })
    }

    /// Images held.
    pub fn len(&self) -> usize {
        self.sizes.len() - self.free.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bytes the images cost, each its whole mip chain.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    pub fn max_images(&self) -> u32 {
        self.max_images
    }

    /// Slots ever used, the bound of [`ImageTable::slot`].
    pub(crate) fn slots(&self) -> u32 {
        self.sizes.len() as u32
    }

    pub(crate) fn tag(&self) -> u64 {
        self.tag
    }

    /// The image in slot `index` and its id, none when free.
    pub(crate) fn slot(&self, index: u32) -> Option<(ImageId, Image<'_>)> {
        let slot = index as usize;
        let size = *self.sizes.get(slot)?;
        if size == [0, 0] {
            return None;
        }
        let id = ImageId::new(index as u16, self.generations[slot]);
        Some((
            id,
            Image {
                size,
                pixels: &self.pixels[slot],
            },
        ))
    }

    fn live(&self, id: ImageId) -> Option<usize> {
        let slot = id.index() as usize;
        let live =
            self.generations.get(slot) == Some(&id.generation()) && self.sizes[slot] != [0, 0];
        live.then_some(slot)
    }
}

/// Bytes an image of `size` costs with every mip, RGBA8.
pub fn chain_bytes(size: [u32; 2]) -> u64 {
    let full = [size[0], size[1], 1];
    (0..mip_levels(full))
        .map(|level| mip_len(full, level) as u64)
        .sum()
}

/// Bytes of mip `level` of an RGBA8 image of `full`.
fn mip_len(full: [u32; 3], level: u8) -> usize {
    let [width, height, _] = mip_size(full, level);
    width as usize * height as usize * 4
}

/// Mips 1.. of `base`, each halved from the one above, packed.
fn build_chain(full: [u32; 3], base: &[u8]) -> Vec<u8> {
    let rest = (1..mip_levels(full))
        .map(|level| mip_len(full, level))
        .sum();
    let mut chain = vec![0u8; rest];
    let mut above_at = 0usize;
    let mut at = 0usize;
    for level in 1..mip_levels(full) {
        let [from_width, from_height, _] = mip_size(full, level - 1);
        let [width, height, _] = mip_size(full, level);
        let (done, out) = chain.split_at_mut(at);
        let above = if level == 1 { base } else { &done[above_at..] };
        let len = mip_len(full, level);
        halve(
            above,
            [from_width, from_height],
            [width, height],
            &mut out[..len],
        );
        above_at = at;
        at += len;
    }
    chain
}

/// `above`, RGBA8 of size `from`, into `out` of size `to`, each texel the
/// bilinear sample of `above` at its centre, edges clamped. What a linear
/// filtered vkCmdBlitImage does, and for an even side exactly the 2 by 2
/// average.
fn halve(above: &[u8], from: [u32; 2], to: [u32; 2], out: &mut [u8]) {
    let stride = from[0] as usize * 4;
    let columns: Vec<(usize, usize, f32)> = (0..to[0])
        .map(|column| {
            taps(
                (column as f32 + 0.5) * from[0] as f32 / to[0] as f32 - 0.5,
                from[0],
            )
        })
        .collect();
    for (row, line) in out.chunks_exact_mut(to[0] as usize * 4).enumerate() {
        let down = (row as f32 + 0.5) * from[1] as f32 / to[1] as f32 - 0.5;
        let (top, bottom, weight_y) = taps(down, from[1]);
        let upper_row = &above[top * stride..][..stride];
        let lower_row = &above[bottom * stride..][..stride];
        for (texel, &(left, right, weight_x)) in
            line.as_chunks_mut::<4>().0.iter_mut().zip(&columns)
        {
            for (channel, value) in texel.iter_mut().enumerate() {
                let at = |line: &[u8], column: usize| f32::from(line[column * 4 + channel]);
                let upper =
                    at(upper_row, left) * (1.0 - weight_x) + at(upper_row, right) * weight_x;
                let lower =
                    at(lower_row, left) * (1.0 - weight_x) + at(lower_row, right) * weight_x;
                *value = (upper * (1.0 - weight_y) + lower * weight_y + 0.5) as u8;
            }
        }
    }
}

/// The two texels either side of `at` in texel space and the weight of
/// the second, clamped into `0..count`.
#[inline]
pub(crate) fn taps(at: f32, count: u32) -> (usize, usize, f32) {
    let floor = at.floor();
    let last = count as f32 - 1.0;
    let first = floor.clamp(0.0, last) as usize;
    let second = (floor + 1.0).clamp(0.0, last) as usize;
    (first, second, at - floor)
}

#[cfg(test)]
mod tests;
