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
//! image costs exactly its own bytes. Images never change in place; make a
//! new one and free the old.
//!
//! Counts and bytes are capped when the table is made, and every refusal is
//! an [`ImageError`].

use core::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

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
            free: Vec::new(),
        }
    }

    /// Copy `rgba`, straight alpha, `size[0] * size[1] * 4` bytes, into a
    /// new image.
    pub fn create(&mut self, size: [u32; 2], rgba: &[u8]) -> Result<ImageId, ImageError> {
        let [width, height] = size;
        if width == 0 || height == 0 {
            return Err(ImageError::Empty);
        }
        if width > MAX_SIDE || height > MAX_SIDE {
            return Err(ImageError::TooLarge { size });
        }
        let need = width as usize * height as usize * 4;
        let source = rgba.get(..need).ok_or(ImageError::ShortPixels {
            need,
            got: rgba.len(),
        })?;
        let free = self.max_bytes - self.bytes;
        if need as u64 > free {
            return Err(ImageError::OverBudget {
                need: need as u64,
                free,
            });
        }
        let index = match self.free.pop() {
            Some(index) => index,
            None if (self.sizes.len() as u32) < self.max_images => {
                self.generations.push(1);
                self.sizes.push([0, 0]);
                self.pixels.push(Vec::new());
                self.sizes.len() as u32 - 1
            }
            None => {
                return Err(ImageError::Full {
                    max: self.max_images,
                });
            }
        };
        if self.tag == 0 {
            self.tag = NEXT_TAG.fetch_add(1, Ordering::Relaxed);
        }
        let slot = index as usize;
        self.sizes[slot] = size;
        self.pixels[slot] = source.to_vec();
        self.bytes += need as u64;
        Ok(ImageId::new(index as u16, self.generations[slot]))
    }

    /// Drop an image. Its id goes stale at once, so quads still naming it
    /// draw nothing; the GPU texture goes once no frame in flight reads it.
    pub fn free(&mut self, id: ImageId) -> Result<(), ImageError> {
        let slot = self.live(id).ok_or(ImageError::Stale(id))?;
        let [width, height] = self.sizes[slot];
        self.bytes -= u64::from(width) * u64::from(height) * 4;
        self.sizes[slot] = [0, 0];
        self.pixels[slot] = Vec::new();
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

    /// Images held.
    pub fn len(&self) -> usize {
        self.sizes.len() - self.free.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Pixel bytes held.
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

#[cfg(test)]
mod tests;
