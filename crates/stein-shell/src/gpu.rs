//! The GPU painter. The quads and atlas paint.rs draws, drawn by stein-gpu.
//!
//! ```text
//! present:  Quad[] ──convert──► ring ──► QuadPass ──► swapchain image ──► compositor
//! paint:    Quad[] ──convert──► ring ──► QuadPass ──► target ──download──► shm regions
//!           atlas bytes ──copy──► atlas heap ──read through a pointer──┘
//! ```
//!
//! Solid and glyph quads come out as paint.rs paints them, pixel for pixel
//! up to the blend's rounding, which tests/gpu_paint.rs checks against the
//! software painter through [`GpuPaint::paint`].
//!
//! The shell presents through [`GpuPaint::present`]: the whole frame is
//! redrawn into a swapchain image each time, and the damage only goes to
//! the compositor as a hint. [`GpuPaint::paint`] reads the frame back into
//! a pixel buffer instead, for tests and for devices that cannot present.
//!
//! One frame in flight. begin_frame waits for the previous frame, which is
//! what makes rewriting the one atlas heap and ring partition safe.
//!
//! Image quads sample one RGBA texture in [`IMAGE_SLOT`], uploaded through
//! a staging heap whenever the scene's image atlas changes version.
//!
//! Picture quads sample their own texture, one per image of the scene's
//! [`ImageTable`], slot `PICTURE_SLOT + index`. Each frame the table is
//! compared with what is on the GPU slot by slot: an image freed has its
//! texture destroyed at this frame's timeline point, so after anything
//! that could still read it, and an image created is uploaded once,
//! through a staging heap holding only the new images' bytes. Only the
//! first mip goes up: the rest of the chain is blitted down from it on the
//! GPU, all new images in one [`Commands::generate_mips`], and the linear
//! clamp sampler is trilinear, so an image drawn at any smaller size is
//! averaged rather than aliased. The slot
//! writes happen after begin_frame waited for the previous frame, the one
//! frame in flight, so no frame in flight reads a slot being rewritten. A
//! quad naming an image the GPU does not hold draws nothing.
//!
//! Swapchains belong to the caller, one per wl_surface, and are passed in
//! to [`GpuPaint::present`]; [`GpuPaint::forget`] destroys one before its
//! surface goes.
//!
//! Each run of frost quads ([`Quad::frost`]) starts a stage, at most
//! [`FROST_STAGES`], and every quad before it is blurred for it:
//!
//! ```text
//! quads before the first run ──► frost base ──down──► 1/2 ─► 1/4 ─► 1/8 ─► 1/16 ──up──► 1/8 ─► 1/4 ─► 1/2
//! each later stage: the quads since the last run drawn onto the base, blurred again
//! target ◄── base copied, then the quads from the last run on, frost quads sampling the 1/2
//! ```
//!
//! A frame without one takes the plain path and costs nothing more. When
//! a frame has one stage and the quads under it are the same as last
//! frame's, a clock ticking beside a menu say, the base and its blur are
//! kept and only the copy and the quads over it are drawn. Glyph atlas bytes are not part of that
//! sameness, so a repacked atlas shows under the glass from the next change
//! below it. The blur spreads a change under the glass past its own rect, so the damage
//! hint grows to cover every frost quad near a damaged rect. A scene that
//! drew its own passes first gets the fallback tint instead, the base
//! would not hold what it drew.
//!
//! TODO(present): the atlas is copied into its heap every frame. The zero
//! copy form has stein-text rasterize straight into the mapping, which
//! needs its atlas storage to be injectable and its dirty rect to reach
//! here through Scene.

use core::fmt;

use stein_gpu::blur::{BlurPass, Step};
use stein_gpu::quad::{GpuQuad, QuadAtlas, QuadKind, QuadPass};
use stein_gpu::{
    Acquired, Adapter, Attachment, Commands, Format, Frame, Gpu, GpuDesc, GpuError, GpuLayout,
    GpuPtr, GpuRange, Hazard, Heap, HeapDesc, Load, MAX_COLOR, MemoryKind, Pass, PresentMode,
    RING_GRAIN, Region, Ring, Stage, Store, Surface, SurfaceDesc, SwapState, Target, Texture,
    TextureDesc, TextureSlot, Usage,
};
use stein_ui::draw::{ImageId, Quad, frost_fallback_at};
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_feedback_v1::{
    self, ZwpLinuxDmabufFeedbackV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::{
    self, ZwpLinuxDmabufV1,
};

use crate::image::{Image, ImageTable, MAX_IMAGES};
use crate::multi::MultiScene;
use crate::paint::{Atlas, BG, Backdrop, Images};

/// How long a frame may take before the painter gives up on the GPU.
const FRAME_TIMEOUT_NS: u64 = 2_000_000_000;

/// Frames in flight. The painter waits on every frame, so one is enough.
const FRAMES: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaintError {
    Gpu(GpuError),
    /// The frame did not finish within FRAME_TIMEOUT_NS.
    Timeout,
    /// The pixel buffer is smaller than the surface it claims to hold.
    ShortBuffer,
}

impl fmt::Display for PaintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gpu(e) => write!(f, "gpu: {e}"),
            Self::Timeout => write!(f, "gpu frame timed out"),
            Self::ShortBuffer => write!(f, "pixel buffer smaller than the surface"),
        }
    }
}

impl std::error::Error for PaintError {}

impl From<GpuError> for PaintError {
    fn from(e: GpuError) -> PaintError {
        PaintError::Gpu(e)
    }
}

/// A buffer heap and its GPU address.
struct Buf {
    heap: Heap,
    base: GpuPtr,
    bytes: u64,
}

/// The texture slot image quads sample.
pub const IMAGE_SLOT: TextureSlot = TextureSlot(0);

/// The image atlas on the GPU and the staging it is uploaded from.
struct ImageTex {
    size: [u32; 2],
    version: u64,
    heap: Heap,
    texture: Texture,
    staging: Buf,
}

/// The first texture slot of the image table, after [`IMAGE_SLOT`].
pub const PICTURE_SLOT: u32 = 1;

/// One image of the table on the GPU, in a heap of its own.
#[derive(Clone, Copy)]
struct PictureTex {
    texture: Texture,
    heap: Heap,
}

/// What the GPU holds of an image table, slot for slot.
#[derive(Default)]
struct Pictures {
    /// The tag of the table mirrored.
    tag: u64,
    /// The id each slot was uploaded for, NONE when it holds nothing.
    ids: Vec<ImageId>,
    textures: Vec<Option<PictureTex>>,
    staging: Option<Buf>,
    uploads: Uploads,
    /// This frame's new textures, whose mips are generated together.
    fresh: Vec<Texture>,
}

/// Images uploaded and their bytes, since the painter opened. The bytes
/// are each image's first mip, the rest are made on the GPU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Uploads {
    pub images: u64,
    pub bytes: u64,
}

/// An upload this frame records before its pass.
#[derive(Clone, Copy)]
struct Upload {
    range: GpuRange,
    texture: Texture,
    size: [u32; 2],
}

/// The first texture slot of the frost chain, after the image table. Slot
/// `FROST_SLOT + level`, the base at level 0.
pub const FROST_SLOT: u32 = PICTURE_SLOT + MAX_IMAGES;

/// Levels the blur goes down, each half the one above.
const FROST_LEVELS: usize = 4;

/// Most blurs a frame makes. Runs of frost quads past it sample the last.
pub const FROST_STAGES: usize = 4;

/// Where each run of frost quads starts, in paint order. A run is frost
/// quads in a row after anything else, the stages of [`gpu`](self).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stages {
    at: [usize; FROST_STAGES],
    len: usize,
}

impl Stages {
    pub fn of(quads: &[Quad]) -> Stages {
        let mut stages = Stages::default();
        let mut before = false;
        for (index, quad) in quads.iter().enumerate() {
            if quad.frost && !before && stages.len < FROST_STAGES {
                stages.at[stages.len] = index;
                stages.len += 1;
            }
            before = quad.frost;
        }
        stages
    }

    pub fn starts(&self) -> &[usize] {
        &self.at[..self.len]
    }

    pub fn first(&self) -> Option<usize> {
        self.starts().first().copied()
    }

    pub fn last(&self) -> Option<usize> {
        self.starts().last().copied()
    }
}

/// How far the taps reach, 1 is the dual filter paper's.
const FROST_SPREAD: f32 = 1.5;

/// How far past a frost quad a change still shows through the blur, in
/// pixels, which damage near a frost quad grows by.
const FROST_REACH: f32 = 96.0;

/// One texture of the frost chain, in a heap of its own.
#[derive(Clone, Copy)]
struct FrostTex {
    texture: Texture,
    heap: Heap,
    size: [u32; 2],
}

/// The frame below the glass and its blurred levels, for one size.
struct Frost {
    size: [u32; 2],
    levels: [FrostTex; FROST_LEVELS + 1],
    /// What the base holds, see [`base_key`], none until it is drawn.
    drawn: Option<u64>,
}

/// The render target and the readback it is copied into, for one size.
struct Canvas {
    size: [u32; 2],
    heap: Heap,
    texture: Texture,
    readback: Buf,
}

/// A frame [`GpuPaint::begin_present`] or [`GpuPaint::begin_paint`]
/// began, and where it draws.
#[derive(Clone, Copy, Debug)]
pub struct Begun {
    frame: Frame,
    target: Target,
    size: [u32; 2],
    /// What the quads draw over when nothing was recorded first.
    clear: [f32; 4],
}

/// A frame begun on a swapchain image.
#[derive(Clone, Copy, Debug)]
pub struct Presenting {
    pub begun: Begun,
    image: Acquired,
    remade: bool,
}

/// What a scene records its own GPU work with, for one frame: passes into
/// `cmds` that render into `target`, which the quads then draw over.
///
/// The device is the shell's, the same one every frame, so what a scene
/// makes on it lasts. Frames run one at a time, `frame.slot` is always
/// below `frames`.
pub struct GpuCtx<'a> {
    pub gpu: &'a mut Gpu,
    pub cmds: &'a mut Commands,
    pub frame: Frame,
    pub target: Target,
    pub size: [u32; 2],
    pub format: Format,
    pub frames: u8,
}

/// The quads and atlas of a frame, in their heaps.
struct Staged {
    list: stein_gpu::Slice<GpuQuad>,
    atlas: QuadAtlas,
    /// For a frosted frame, `list` is what goes under the first glass and
    /// this the rest.
    over: Option<Over>,
}

/// What a frosted frame draws past the base: the quads between runs onto
/// the base, then onto its target the base copied and the last run on.
struct Over {
    between: [Option<stein_gpu::Slice<GpuQuad>>; FROST_STAGES],
    copy: stein_gpu::Slice<GpuQuad>,
    rest: stein_gpu::Slice<GpuQuad>,
}

pub struct GpuPaint {
    gpu: Gpu,
    pass: QuadPass,
    ring: Ring,
    ring_heap: Heap,
    atlas: Option<Buf>,
    canvas: Option<Canvas>,
    cmds: Commands,
    images: Option<ImageTex>,
    pictures: Pictures,
    frost: Option<Frost>,
    /// Made with the first frosted frame.
    blur: Option<BlurPass>,
    /// The damage hint grown around frost quads, reused.
    grown: Vec<[u32; 4]>,
    /// Frames that drew and blurred the frost base, since the painter opened.
    blurs: u64,
}

impl Drop for GpuPaint {
    fn drop(&mut self) {
        let errors = self.gpu.validation_errors();
        if errors > 0 {
            eprintln!("stein-shell: {errors} vulkan validation errors, see above");
        }
    }
}

impl GpuPaint {
    /// A device by `adapter`, validated in debug builds.
    pub fn open(adapter: Adapter) -> Result<GpuPaint, PaintError> {
        let desc = GpuDesc {
            adapter,
            frames: FRAMES,
            texture_slots: FROST_SLOT + FROST_LEVELS as u32 + 1,
            // A heap per image, the rest for the painter's own.
            max_heaps: 64 + MAX_IMAGES + FROST_LEVELS as u32 + 1,
            ..GpuDesc::default()
        };
        let mut gpu = Gpu::open(&desc)?;
        let pass = QuadPass::new(&mut gpu, Format::Bgra8Unorm)?;
        let (ring_heap, ring) = ring(&mut gpu, 1 << 20)?;
        Ok(GpuPaint {
            gpu,
            pass,
            ring,
            ring_heap,
            atlas: None,
            canvas: None,
            cmds: Commands::with_capacity(16, 256, 1),
            images: None,
            pictures: Pictures::default(),
            frost: None,
            blur: None,
            grown: Vec::new(),
            blurs: 0,
        })
    }

    pub fn gpu(&self) -> &Gpu {
        &self.gpu
    }

    /// Images of the table uploaded so far and their bytes.
    pub fn uploads(&self) -> Uploads {
        self.pictures.uploads
    }

    /// Frames that drew and blurred what is under the glass, the rest kept it.
    pub fn blurs(&self) -> u64 {
        self.blurs
    }

    /// Images of the table the GPU holds now.
    pub fn pictures_held(&self) -> usize {
        self.pictures.textures.iter().flatten().count()
    }

    /// Whether [`GpuPaint::present`] can work on this device.
    pub fn can_present(&self) -> bool {
        self.gpu.caps().present
    }

    /// Draw `quads` over the background into the next swapchain image of
    /// `wl` at `size` and present it, `damage` as the compositor's hint.
    /// `swap` is `wl`'s swapchain, made on first use and remade when the
    /// size changes or it goes stale. Presenting commits `wl`, so anything
    /// double-buffered the caller set on it rides along.
    #[allow(clippy::too_many_arguments)]
    pub fn present(
        &mut self,
        conn: &Connection,
        wl: &WlSurface,
        swap: &mut Option<Surface>,
        size: [u32; 2],
        quads: &[Quad],
        atlas: &Atlas<'_>,
        damage: &[[u32; 4]],
    ) -> Result<(), PaintError> {
        match self.begin_present(conn, wl, swap, size)? {
            Some(p) => self.finish_present(p, false, quads, atlas, damage),
            None => Ok(()),
        }
    }

    /// The first half of [`GpuPaint::present`]: a frame begun and the next
    /// swapchain image acquired, none when `size` is empty. Record into it
    /// through [`GpuPaint::ctx`], then [`GpuPaint::finish_present`].
    pub fn begin_present(
        &mut self,
        conn: &Connection,
        wl: &WlSurface,
        swap: &mut Option<Surface>,
        size: [u32; 2],
    ) -> Result<Option<Presenting>, PaintError> {
        self.begin_present_on(conn, wl, swap, size, Backdrop::Opaque)
    }

    /// [`GpuPaint::begin_present`] over `bd`. A clear backdrop presents
    /// with alpha, so what is under the surface shows where nothing is
    /// drawn. The swapchain is remade when that changes.
    pub fn begin_present_on(
        &mut self,
        conn: &Connection,
        wl: &WlSurface,
        swap: &mut Option<Surface>,
        size: [u32; 2],
        bd: Backdrop,
    ) -> Result<Option<Presenting>, PaintError> {
        if size[0] == 0 || size[1] == 0 {
            return Ok(None);
        }
        let (surface, mut remade) = self.surface_for(conn, wl, swap, size, bd)?;
        let frame = self.gpu.begin_frame()?;
        let image = match self.gpu.acquire(surface, frame) {
            Err(GpuError::OutOfDate) => {
                self.gpu.resize_surface(surface, size)?;
                remade = true;
                self.gpu.acquire(surface, frame)?
            }
            other => other?,
        };
        self.cmds.clear();
        Ok(Some(Presenting {
            begun: Begun {
                frame,
                target: Target::Swapchain(surface),
                size: image.size,
                clear: clear_of(bd),
            },
            image,
            remade,
        }))
    }

    /// What a scene records its own passes with, into `b`'s target.
    pub fn ctx(&mut self, b: &Begun) -> GpuCtx<'_> {
        GpuCtx {
            gpu: &mut self.gpu,
            cmds: &mut self.cmds,
            frame: b.frame,
            target: b.target,
            size: b.size,
            format: Format::Bgra8Unorm,
            frames: FRAMES,
        }
    }

    /// Draw `quads` into the image `p` holds and present it. Over what was
    /// recorded into it when `drew`, over the background otherwise.
    pub fn finish_present(
        &mut self,
        p: Presenting,
        drew: bool,
        quads: &[Quad],
        atlas: &Atlas<'_>,
        damage: &[[u32; 4]],
    ) -> Result<(), PaintError> {
        let stages = if drew {
            Stages::default()
        } else {
            Stages::of(quads)
        };
        let split = stages.first();
        self.fit_frost(split, p.begun.size)?;
        let list = self.stage_quads(p.begun.frame, quads, atlas, stages)?;
        let under = split.map_or(0, |split| {
            base_key(quads.get(..split).unwrap_or(&[]), atlas, p.begun.clear)
        });
        self.record_frame(&p.begun, list, drew, under);
        self.gpu.submit(p.begun.frame, &[&self.cmds])?;
        if let Some(split) = split {
            grow_damage(
                damage,
                quads.get(split..).unwrap_or(&[]),
                p.begun.size,
                &mut self.grown,
            );
        }
        let damage = if split.is_some() {
            &self.grown[..]
        } else {
            damage
        };
        // A new swapchain's first frames are whole, so no hint: the
        // compositor then takes the entire surface as damaged.
        let damage = if p.remade { &[][..] } else { damage };
        match self.gpu.present(p.image, damage) {
            // Rendered and stale, the next frame remakes the swapchain.
            Ok(()) | Err(GpuError::OutOfDate) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Grow the atlas heap and ring to fit, copy the atlas, the image
    /// atlas and `quads` in, and record the image upload. With `stages`
    /// the quads before the first go under the glass, those between runs
    /// onto the base, and a copy of the base and the rest over it.
    fn stage_quads(
        &mut self,
        frame: Frame,
        quads: &[Quad],
        atlas: &Atlas<'_>,
        stages: Stages,
    ) -> Result<Staged, PaintError> {
        let split = stages.first();
        self.fit_frame(atlas, quads.len() + 1)?;
        self.ring.begin_frame(frame.slot)?;
        let upload = self.prepare_images(&atlas.images)?;
        record_upload(&mut self.cmds, upload);
        self.sync_pictures(atlas.images.table)?;
        let atlas = self.upload_atlas(atlas)?;
        let mapped = self.gpu.mapped_mut(self.ring_heap)?;
        let ids = &self.pictures.ids;
        let under = quads.get(..split.unwrap_or(quads.len())).unwrap_or(quads);
        let list = self.ring.push_iter(
            mapped,
            under.iter().map(|quad| checked_quad(ids, quad, false)),
        )?;
        let (Some(_), Some(frost)) = (split, self.frost.as_ref()) else {
            return Ok(Staged {
                list,
                atlas,
                over: None,
            });
        };
        let starts = stages.starts();
        let mut between = [None; FROST_STAGES];
        for (slot, pair) in between.iter_mut().zip(starts.windows(2)) {
            let run = quads.get(pair[0]..pair[1]).unwrap_or(&[]);
            *slot = Some(
                self.ring
                    .push_iter(mapped, run.iter().map(|quad| checked_quad(ids, quad, true)))?,
            );
        }
        let copy = self.ring.push(mapped, &[base_copy(frost.size)])?;
        let last = quads
            .get(stages.last().unwrap_or(quads.len())..)
            .unwrap_or(&[]);
        let rest = self.ring.push_iter(
            mapped,
            last.iter().map(|quad| checked_quad(ids, quad, true)),
        )?;
        Ok(Staged {
            list,
            atlas,
            over: Some(Over {
                between,
                copy,
                rest,
            }),
        })
    }

    /// The frost chain at `size` when this frame has glass, made or remade
    /// along with the blur pipeline as needed.
    fn fit_frost(&mut self, split: Option<usize>, size: [u32; 2]) -> Result<(), PaintError> {
        if split.is_none() {
            return Ok(());
        }
        if self.blur.is_none() {
            self.blur = Some(BlurPass::new(&mut self.gpu, Format::Bgra8Unorm)?);
        }
        if self.frost.as_ref().is_some_and(|frost| frost.size == size) {
            return Ok(());
        }
        self.drop_frost()?;
        let mut levels = [None; FROST_LEVELS + 1];
        for (level, slot) in levels.iter_mut().enumerate() {
            let tex = frost_tex(&mut self.gpu, level_size(size, level))?;
            self.gpu
                .set_slot(TextureSlot(FROST_SLOT + level as u32), tex.texture)?;
            *slot = Some(tex);
        }
        let levels = levels.map(|level| level.ok_or(PaintError::ShortBuffer));
        let [a, b, c, d, e] = levels;
        self.frost = Some(Frost {
            size,
            levels: [a?, b?, c?, d?, e?],
            drawn: None,
        });
        Ok(())
    }

    fn drop_frost(&mut self) -> Result<(), GpuError> {
        let Some(old) = self.frost.take() else {
            return Ok(());
        };
        let now = self.gpu.last_point();
        for level in old.levels {
            self.gpu.destroy_texture(level.texture, now)?;
            self.gpu.destroy_heap(level.heap, now)?;
        }
        Ok(())
    }

    /// Record the quads into `b`'s target, through the frost chain when
    /// the frame has glass. `under` is what the base holds this frame, its
    /// drawing and blur skipped when the base already holds it.
    fn record_frame(&mut self, b: &Begun, staged: Staged, drew: bool, under: u64) {
        let (Some(over), Some(frost), Some(blur)) = (&staged.over, &mut self.frost, &self.blur)
        else {
            record_quads(&mut self.cmds, &self.pass, b, staged, drew);
            return;
        };
        let cmds = &mut self.cmds;
        let one_stage = over.between.iter().all(Option::is_none);
        if !one_stage || frost.drawn != Some(under) {
            // A base drawn over by later stages holds more than `under`
            frost.drawn = one_stage.then_some(under);
            let base = frost.levels[0];
            cmds.begin_pass(one_target(
                Target::Texture(base.texture),
                Load::Clear(b.clear),
                b.size,
            ));
            self.pass.record(cmds, staged.list, b.size, staged.atlas);
            cmds.end_pass();
            record_blur(cmds, blur, frost);
            self.blurs += 1;
            for run in over.between.iter().flatten() {
                cmds.barrier(Stage::COLOR_OUT, Stage::FRAGMENT, Hazard::NONE);
                cmds.begin_pass(one_target(
                    Target::Texture(base.texture),
                    Load::Keep,
                    b.size,
                ));
                self.pass.record(cmds, *run, b.size, staged.atlas);
                cmds.end_pass();
                record_blur(cmds, blur, frost);
                self.blurs += 1;
            }
        }
        cmds.barrier(Stage::COLOR_OUT, Stage::FRAGMENT, Hazard::NONE);
        cmds.begin_pass(one_target(b.target, Load::Clear(b.clear), b.size));
        self.pass.record(cmds, over.copy, b.size, QuadAtlas::NONE);
        self.pass.record(cmds, over.rest, b.size, staged.atlas);
        cmds.end_pass();
    }

    /// The swapchain for `wl` at `size`, made or remade as needed, and
    /// whether it was.
    fn surface_for(
        &mut self,
        conn: &Connection,
        wl: &WlSurface,
        swap: &mut Option<Surface>,
        size: [u32; 2],
        bd: Backdrop,
    ) -> Result<(Surface, bool), PaintError> {
        let alpha = bd == Backdrop::Clear;
        if let Some(s) = *swap
            && self.gpu.surface_desc(s)?.alpha != alpha
        {
            *swap = None;
            self.gpu.destroy_surface(s)?;
        }
        let Some(s) = *swap else {
            let desc = SurfaceDesc {
                alpha,
                mode: PresentMode::Mailbox,
                ..SurfaceDesc::new(size)
            };
            let s = self.gpu.create_surface(conn, wl, &desc)?;
            *swap = Some(s);
            return Ok((s, true));
        };
        let (state, extent) = self.gpu.surface_state(s)?;
        let stale = state == SwapState::Stale || extent != size;
        if stale {
            self.gpu.resize_surface(s, size)?;
        }
        Ok((s, stale))
    }

    /// Draw `quads` over the background into a `size` surface and copy
    /// `regions` of it into `pixels`, rows `stride_px` apart. What
    /// paint::paint_regions does, on the GPU.
    pub fn paint(
        &mut self,
        pixels: &mut [u32],
        stride_px: usize,
        size: [u32; 2],
        quads: &[Quad],
        atlas: &Atlas<'_>,
        regions: &[[u32; 4]],
    ) -> Result<(), PaintError> {
        self.paint_on(
            Backdrop::Opaque,
            pixels,
            stride_px,
            size,
            quads,
            atlas,
            regions,
        )
    }

    /// [`GpuPaint::paint`] over `bd`, what paint::paint_regions_on does.
    #[allow(clippy::too_many_arguments)]
    pub fn paint_on(
        &mut self,
        bd: Backdrop,
        pixels: &mut [u32],
        stride_px: usize,
        size: [u32; 2],
        quads: &[Quad],
        atlas: &Atlas<'_>,
        regions: &[[u32; 4]],
    ) -> Result<(), PaintError> {
        if regions.is_empty() {
            return Ok(());
        }
        if stride_px < size[0] as usize || pixels.len() < stride_px * size[1] as usize {
            return Err(PaintError::ShortBuffer);
        }
        match self.begin_paint_on(size, bd)? {
            Some(b) => self.finish_paint(b, false, pixels, stride_px, quads, atlas, regions),
            None => Ok(()),
        }
    }

    /// The first half of [`GpuPaint::paint`]: a frame begun on an
    /// offscreen canvas of `size`, none when it is empty. Record into it
    /// through [`GpuPaint::ctx`], then [`GpuPaint::finish_paint`]. What a
    /// headless shot of a scene that draws its own passes goes through.
    pub fn begin_paint(&mut self, size: [u32; 2]) -> Result<Option<Begun>, PaintError> {
        self.begin_paint_on(size, Backdrop::Opaque)
    }

    /// [`GpuPaint::begin_paint`] over `bd`. Over a clear backdrop the
    /// pixels come back as premultiplied ARGB.
    pub fn begin_paint_on(
        &mut self,
        size: [u32; 2],
        bd: Backdrop,
    ) -> Result<Option<Begun>, PaintError> {
        if size[0] == 0 || size[1] == 0 {
            return Ok(None);
        }
        if self.canvas.as_ref().is_none_or(|c| c.size != size) {
            self.drop_canvas()?;
            self.canvas = Some(canvas(&mut self.gpu, size)?);
        }
        let texture = self.canvas.as_ref().ok_or(PaintError::ShortBuffer)?.texture;
        let frame = self.gpu.begin_frame()?;
        self.cmds.clear();
        Ok(Some(Begun {
            frame,
            target: Target::Texture(texture),
            size,
            clear: clear_of(bd),
        }))
    }

    /// Draw `quads` onto `b`'s canvas, over what was recorded into it when
    /// `drew`, wait, and copy `regions` into `pixels`.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_paint(
        &mut self,
        b: Begun,
        drew: bool,
        pixels: &mut [u32],
        stride_px: usize,
        quads: &[Quad],
        atlas: &Atlas<'_>,
        regions: &[[u32; 4]],
    ) -> Result<(), PaintError> {
        let [w, h] = b.size;
        if stride_px < w as usize || pixels.len() < stride_px * h as usize {
            return Err(PaintError::ShortBuffer);
        }
        let stages = if drew {
            Stages::default()
        } else {
            Stages::of(quads)
        };
        let split = stages.first();
        self.fit_frost(split, b.size)?;
        let list = self.stage_quads(b.frame, quads, atlas, stages)?;
        let under = split.map_or(0, |split| {
            base_key(quads.get(..split).unwrap_or(&[]), atlas, b.clear)
        });
        self.record_frame(&b, list, drew, under);
        let canvas = self.canvas.as_ref().ok_or(PaintError::ShortBuffer)?;
        record_download(&mut self.cmds, canvas);
        let point = self.gpu.submit(b.frame, &[&self.cmds])?;
        if !self.gpu.wait(point, FRAME_TIMEOUT_NS)? {
            return Err(PaintError::Timeout);
        }
        let heap = canvas.readback.heap;
        let texels = self.gpu.mapped_mut(heap)?;
        copy_regions(texels, w as usize, pixels, stride_px, regions);
        Ok(())
    }

    /// Grow the atlas heap and ring to this frame's atlas and quads.
    fn fit_frame(&mut self, atlas: &Atlas<'_>, quads: usize) -> Result<(), PaintError> {
        let need = (atlas.pixels.len() as u64).next_multiple_of(4).max(4);
        if self.atlas.as_ref().is_none_or(|a| a.bytes < need) {
            self.drop_atlas()?;
            self.atlas = Some(buf(
                &mut self.gpu,
                MemoryKind::Mapped,
                need.next_power_of_two(),
            )?);
        }
        let need = (quads * GpuQuad::SIZE) as u64;
        if need > self.ring.partition() {
            self.gpu
                .destroy_heap(self.ring_heap, self.gpu.last_point())?;
            (self.ring_heap, self.ring) = ring(&mut self.gpu, need.next_power_of_two())?;
        }
        Ok(())
    }

    fn drop_canvas(&mut self) -> Result<(), GpuError> {
        let Some(old) = self.canvas.take() else {
            return Ok(());
        };
        let now = self.gpu.last_point();
        self.gpu.destroy_texture(old.texture, now)?;
        self.gpu.destroy_heap(old.heap, now)?;
        self.gpu.destroy_heap(old.readback.heap, now)
    }

    fn drop_atlas(&mut self) -> Result<(), GpuError> {
        match self.atlas.take() {
            Some(old) => self.gpu.destroy_heap(old.heap, self.gpu.last_point()),
            None => Ok(()),
        }
    }

    /// Destroy a swapchain, before the wl_surface it presents to goes.
    pub fn forget(&mut self, swap: Surface) -> Result<(), PaintError> {
        self.gpu.destroy_surface(swap).map_err(PaintError::from)
    }

    /// Stage the image atlas when it changed since the last upload, making
    /// its texture when the size did. The previous frame has finished, so
    /// the staging heap and the slot are free to rewrite.
    fn prepare_images(&mut self, img: &Images<'_>) -> Result<Option<Upload>, PaintError> {
        if !img.is_usable() {
            return Ok(None);
        }
        let current = self.images.as_ref();
        if current.is_some_and(|t| t.size == img.size && t.version == img.version) {
            return Ok(None);
        }
        if current.is_none_or(|t| t.size != img.size) {
            self.drop_images()?;
            let t = image_tex(&mut self.gpu, img.size)?;
            self.gpu.set_slot(IMAGE_SLOT, t.texture)?;
            self.images = Some(t);
        }
        let Some(t) = self.images.as_mut() else {
            return Ok(None);
        };
        let n = img.size[0] as usize * img.size[1] as usize * 4;
        let mapped = self.gpu.mapped_mut(t.staging.heap)?;
        mapped
            .get_mut(..n)
            .ok_or(PaintError::ShortBuffer)?
            .copy_from_slice(&img.pixels[..n]);
        t.version = img.version;
        Ok(Some(Upload {
            range: GpuRange {
                ptr: t.staging.base,
                bytes: n as u64,
            },
            texture: t.texture,
            size: t.size,
        }))
    }

    fn drop_images(&mut self) -> Result<(), GpuError> {
        let Some(old) = self.images.take() else {
            return Ok(());
        };
        let now = self.gpu.last_point();
        self.gpu.destroy_texture(old.texture, now)?;
        self.gpu.destroy_heap(old.heap, now)?;
        self.gpu.destroy_heap(old.staging.heap, now)
    }

    /// Bring the GPU's images in line with `table`, see the module notes.
    /// Destroys what was freed, then uploads what is new in one batch of
    /// copies ahead of the pass.
    fn sync_pictures(&mut self, table: &ImageTable) -> Result<(), PaintError> {
        if self.pictures.tag != table.tag() {
            for index in 0..self.pictures.ids.len() {
                self.drop_picture(index)?;
            }
            self.pictures.tag = table.tag();
        }
        let slots = table.slots() as usize;
        if self.pictures.ids.len() < slots {
            self.pictures.ids.resize(slots, ImageId::NONE);
            self.pictures.textures.resize(slots, None);
        }
        let mut need = 0u64;
        for index in 0..self.pictures.ids.len() {
            let held = table.slot(index as u32);
            if self.pictures.ids[index] == held.map_or(ImageId::NONE, |(id, _)| id) {
                continue;
            }
            self.drop_picture(index)?;
            if let Some((_, image)) = held {
                need += staged_len(&image);
            }
        }
        if need == 0 {
            return Ok(());
        }
        let (heap, base) = self.fit_staging(need)?;
        let mut offset = 0u64;
        self.pictures.fresh.clear();
        for index in 0..slots {
            let Some((id, image)) = table.slot(index as u32) else {
                continue;
            };
            if self.pictures.ids[index] == id {
                continue;
            }
            let tex = picture_tex(&mut self.gpu, image.size)?;
            self.pictures.textures[index] = Some(tex);
            self.gpu
                .set_slot(TextureSlot(PICTURE_SLOT + index as u32), tex.texture)?;
            let bytes = image.pixels.len() as u64;
            let mapped = self.gpu.mapped_mut(heap)?;
            mapped
                .get_mut(offset as usize..(offset + bytes) as usize)
                .ok_or(PaintError::ShortBuffer)?
                .copy_from_slice(image.pixels);
            let range = GpuRange {
                ptr: base.offset(offset),
                bytes,
            };
            self.cmds
                .upload(range, tex.texture, Region::d2([0, 0], image.size));
            self.pictures.fresh.push(tex.texture);
            self.pictures.ids[index] = id;
            self.pictures.uploads.images += 1;
            self.pictures.uploads.bytes += bytes;
            offset += staged_len(&image);
        }
        self.cmds
            .barrier(Stage::TRANSFER, Stage::TRANSFER, Hazard::NONE);
        self.cmds.generate_mips(&self.pictures.fresh);
        self.cmds
            .barrier(Stage::TRANSFER, Stage::FRAGMENT, Hazard::NONE);
        Ok(())
    }

    /// Destroy slot `index`'s texture once this frame is done with it.
    fn drop_picture(&mut self, index: usize) -> Result<(), GpuError> {
        if let Some(id) = self.pictures.ids.get_mut(index) {
            *id = ImageId::NONE;
        }
        let Some(tex) = self.pictures.textures.get_mut(index).and_then(Option::take) else {
            return Ok(());
        };
        let now = self.gpu.last_point();
        self.gpu.destroy_texture(tex.texture, now)?;
        self.gpu.destroy_heap(tex.heap, now)
    }

    /// The staging heap, grown to hold `need` bytes, and its address.
    fn fit_staging(&mut self, need: u64) -> Result<(Heap, GpuPtr), GpuError> {
        if let Some(staging) = self
            .pictures
            .staging
            .as_ref()
            .filter(|staging| staging.bytes >= need)
        {
            return Ok((staging.heap, staging.base));
        }
        if let Some(old) = self.pictures.staging.take() {
            self.gpu.destroy_heap(old.heap, self.gpu.last_point())?;
        }
        let staging = buf(
            &mut self.gpu,
            MemoryKind::Mapped,
            need.next_power_of_two().max(1 << 16),
        )?;
        let found = (staging.heap, staging.base);
        self.pictures.staging = Some(staging);
        Ok(found)
    }

    /// Copy the atlas bytes into their heap and say where they are.
    fn upload_atlas(&mut self, atlas: &Atlas<'_>) -> Result<QuadAtlas, PaintError> {
        let Some(buf) = self.atlas.as_ref() else {
            return Ok(QuadAtlas::NONE);
        };
        let n = atlas.pixels.len();
        let expected = atlas.size[0] as usize * atlas.size[1] as usize;
        if n == 0 || n < expected {
            return Ok(QuadAtlas::NONE);
        }
        let (heap, ptr) = (buf.heap, buf.base);
        let mapped = self.gpu.mapped_mut(heap)?;
        mapped
            .get_mut(..n)
            .ok_or(PaintError::ShortBuffer)?
            .copy_from_slice(atlas.pixels);
        Ok(QuadAtlas {
            ptr,
            size: atlas.size,
        })
    }
}

/// A software quad as the shader reads it.
pub fn gpu_quad(q: &Quad) -> GpuQuad {
    let (slot, kind) = if q.is_textured() {
        (IMAGE_SLOT, QuadKind::Coverage)
    } else if q.is_picture() {
        (
            TextureSlot(PICTURE_SLOT + q.picture.index()),
            QuadKind::ImageLinear,
        )
    } else if q.is_image() {
        (IMAGE_SLOT, QuadKind::Image)
    } else {
        (IMAGE_SLOT, QuadKind::Solid)
    };
    GpuQuad {
        rect: [q.rect.min[0], q.rect.min[1], q.rect.max[0], q.rect.max[1]],
        clip: [q.clip.min[0], q.clip.min[1], q.clip.max[0], q.clip.max[1]],
        uv: q.uv,
        color: q.color,
        slot,
        kind,
        radius: q.shape.radius,
        stroke: q.shape.stroke,
        blur: q.shape.blur,
    }
}

/// [`gpu_quad`], with a picture the GPU does not hold under that id
/// collapsed to nothing, so a stale id never samples another image, and a
/// frost quad the fallback tint unless `frosted`, when the blur is there.
fn checked_quad(held: &[ImageId], quad: &Quad, frosted: bool) -> GpuQuad {
    let mut out = gpu_quad(quad);
    if quad.frost {
        if frosted {
            out.slot = TextureSlot(FROST_SLOT + 1);
            out.kind = QuadKind::Frost;
        } else {
            out.color = frost_fallback_at(quad.color, quad.opacity());
            out.uv = [0.0; 4];
        }
    }
    if quad.is_picture() && held.get(quad.picture.index() as usize) != Some(&quad.picture) {
        out.rect = [0.0; 4];
    }
    out
}

/// The base blurred down and back up to the level frost quads sample.
fn record_blur(cmds: &mut Commands, blur: &BlurPass, frost: &Frost) {
    for (from, to, step) in frost_steps() {
        cmds.barrier(Stage::COLOR_OUT, Stage::FRAGMENT, Hazard::NONE);
        let to = frost.levels[to];
        blur.record(
            cmds,
            TextureSlot(FROST_SLOT + from as u32),
            to.texture,
            to.size,
            step,
            FROST_SPREAD,
        );
    }
}

/// `damage`, and every frost quad of `over` within [`FROST_REACH`] of a
/// damaged rect, into `out`, all clamped to `size`.
pub fn grow_damage(damage: &[[u32; 4]], over: &[Quad], size: [u32; 2], out: &mut Vec<[u32; 4]>) {
    out.clear();
    out.extend_from_slice(damage);
    for quad in over.iter().filter(|quad| quad.frost) {
        let x0 = quad.rect.min[0].max(quad.clip.min[0]).max(0.0);
        let y0 = quad.rect.min[1].max(quad.clip.min[1]).max(0.0);
        let x1 = quad.rect.max[0].min(quad.clip.max[0]).min(size[0] as f32);
        let y1 = quad.rect.max[1].min(quad.clip.max[1]).min(size[1] as f32);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let near = damage.iter().any(|&[x, y, w, h]| {
            let (x, y, w, h) = (x as f32, y as f32, w as f32, h as f32);
            x < x1 + FROST_REACH
                && x + w > x0 - FROST_REACH
                && y < y1 + FROST_REACH
                && y + h > y0 - FROST_REACH
        });
        if near {
            let (x0, y0) = (x0.floor() as u32, y0.floor() as u32);
            out.push([x0, y0, x1.ceil() as u32 - x0, y1.ceil() as u32 - y0]);
        }
    }
}

/// What a frost base drawn from `quads` over `clear` holds, FNV-1a over
/// every field that changes a pixel, the image atlas's version and the
/// glyph atlas's size.
fn base_key(quads: &[Quad], atlas: &Atlas<'_>, clear: [f32; 4]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut eat = |word: u32| {
        for byte in word.to_le_bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    };
    for value in clear {
        eat(value.to_bits());
    }
    eat(atlas.size[0]);
    eat(atlas.size[1]);
    eat(atlas.images.version as u32);
    eat((atlas.images.version >> 32) as u32);
    for quad in quads {
        for value in [quad.rect.min, quad.rect.max, quad.clip.min, quad.clip.max]
            .into_iter()
            .flatten()
        {
            eat(value.to_bits());
        }
        for value in quad.uv {
            eat(value.to_bits());
        }
        eat(quad.color);
        eat(quad.picture.0);
        eat(u32::from_le_bytes(quad.shape.radius));
        eat(u32::from(quad.shape.stroke)
            | u32::from(quad.layer) << 8
            | u32::from(quad.image) << 16
            | u32::from(quad.frost) << 17);
        eat(u32::from(quad.shape.blur));
    }
    hash
}

/// The blur's passes, level from, level to, which way. Down to the last
/// level and back up to the first, which the frost quads sample.
fn frost_steps() -> impl Iterator<Item = (usize, usize, Step)> {
    let down = (0..FROST_LEVELS).map(|level| (level, level + 1, Step::Down));
    let up = (1..FROST_LEVELS)
        .rev()
        .map(|level| (level + 1, level, Step::Up));
    down.chain(up)
}

/// The size of frost `level` for a frame of `size`, halved and rounded up.
fn level_size(size: [u32; 2], level: usize) -> [u32; 2] {
    size.map(|side| side.div_ceil(1 << level).max(1))
}

/// The quad that copies the frost base onto the target texel for pixel.
fn base_copy(size: [u32; 2]) -> GpuQuad {
    let all = [0.0, 0.0, size[0] as f32, size[1] as f32];
    GpuQuad {
        rect: all,
        clip: all,
        uv: [0.0, 0.0, 1.0, 1.0],
        color: 0xffff_ffff,
        slot: TextureSlot(FROST_SLOT),
        kind: QuadKind::Image,
        radius: [0; 4],
        stroke: 0,
        blur: 0,
    }
}

/// A pass with one colour target.
fn one_target(target: Target, load: Load, size: [u32; 2]) -> Pass {
    let mut color = [None; MAX_COLOR];
    color[0] = Some(Attachment {
        target,
        load,
        store: Store::Store,
    });
    Pass {
        color,
        depth: None,
        size,
    }
}

/// A frost chain texture, rendered to and then sampled.
fn frost_tex(gpu: &mut Gpu, size: [u32; 2]) -> Result<FrostTex, GpuError> {
    let desc = TextureDesc::d2(size, Format::Bgra8Unorm, Usage::COLOR.with(Usage::SAMPLED));
    let (bytes, _) = gpu.texture_footprint(&desc)?;
    let heap = gpu.create_heap(&HeapDesc {
        kind: MemoryKind::Textures,
        bytes,
    })?;
    match gpu.create_texture(&desc, heap, 0) {
        Ok(texture) => Ok(FrostTex {
            texture,
            heap,
            size,
        }),
        Err(err) => {
            let _ = gpu.destroy_heap(heap, gpu.last_point());
            Err(err)
        }
    }
}

/// Bytes an image takes in the staging heap, rounded so the next starts
/// aligned.
fn staged_len(image: &Image<'_>) -> u64 {
    (image.pixels.len() as u64).next_multiple_of(16)
}

/// A texture with a full mip chain, blitted down from the first mip.
fn picture_tex(gpu: &mut Gpu, size: [u32; 2]) -> Result<PictureTex, GpuError> {
    let usage = Usage::SAMPLED.with(Usage::COPY_DST).with(Usage::COPY_SRC);
    let desc = TextureDesc::d2(size, Format::Rgba8Unorm, usage).with_mip_chain();
    let (bytes, _) = gpu.texture_footprint(&desc)?;
    let heap = gpu.create_heap(&HeapDesc {
        kind: MemoryKind::Textures,
        bytes,
    })?;
    match gpu.create_texture(&desc, heap, 0) {
        Ok(texture) => Ok(PictureTex { texture, heap }),
        Err(err) => {
            let _ = gpu.destroy_heap(heap, gpu.last_point());
            Err(err)
        }
    }
}

/// Draw the quads into `b`'s target, over what a scene drew there when
/// `drew`, over the background otherwise.
fn record_quads(c: &mut Commands, pass: &QuadPass, b: &Begun, s: Staged, drew: bool) {
    let load = if drew {
        c.barrier(Stage::COLOR_OUT, Stage::COLOR_OUT, Hazard::NONE);
        Load::Keep
    } else {
        Load::Clear(b.clear)
    };
    let mut color = [None; MAX_COLOR];
    color[0] = Some(Attachment {
        target: b.target,
        load,
        store: Store::Store,
    });
    c.begin_pass(Pass {
        color,
        depth: None,
        size: b.size,
    });
    pass.record(c, s.list, b.size, s.atlas);
    c.end_pass();
}

/// Read the whole canvas back.
fn record_download(c: &mut Commands, canvas: &Canvas) {
    let [w, h] = canvas.size;
    c.barrier(Stage::COLOR_OUT, Stage::TRANSFER, Hazard::NONE);
    let range = GpuRange {
        ptr: canvas.readback.base,
        bytes: u64::from(w) * u64::from(h) * 4,
    };
    c.download(canvas.texture, Region::d2([0, 0], canvas.size), range);
    c.barrier(Stage::TRANSFER, Stage::HOST, Hazard::NONE);
}

/// Copy the staged image atlas into its texture ahead of the pass.
fn record_upload(c: &mut Commands, upload: Option<Upload>) {
    if let Some(u) = upload {
        c.upload(u.range, u.texture, Region::d2([0, 0], u.size));
        c.barrier(Stage::TRANSFER, Stage::FRAGMENT, Hazard::NONE);
    }
}

fn image_tex(gpu: &mut Gpu, size: [u32; 2]) -> Result<ImageTex, GpuError> {
    let usage = Usage::SAMPLED.with(Usage::COPY_DST);
    let desc = TextureDesc::d2(size, Format::Rgba8Unorm, usage);
    let (bytes, _) = gpu.texture_footprint(&desc)?;
    let heap = gpu.create_heap(&HeapDesc {
        kind: MemoryKind::Textures,
        bytes,
    })?;
    let texture = gpu.create_texture(&desc, heap, 0)?;
    let staging = buf(
        gpu,
        MemoryKind::Mapped,
        u64::from(size[0]) * u64::from(size[1]) * 4,
    )?;
    Ok(ImageTex {
        size,
        version: 0,
        heap,
        texture,
        staging,
    })
}

/// paint.rs's background as a clear colour, or nothing at all.
fn clear_of(bd: Backdrop) -> [f32; 4] {
    let channel = |shift: u32| ((BG >> shift) & 0xff) as f32 / 255.0;
    match bd {
        Backdrop::Opaque => [channel(16), channel(8), channel(0), 1.0],
        Backdrop::Clear => [0.0; 4],
    }
}

/// BGRA bytes are XRGB words on a little endian machine, the shm format.
fn copy_regions(
    texels: &[u8],
    w: usize,
    pixels: &mut [u32],
    stride_px: usize,
    regions: &[[u32; 4]],
) {
    for &[x, y, rw, rh] in regions {
        for row in y as usize..(y + rh) as usize {
            copy_span(texels, w, pixels, stride_px, [x as usize, row, rw as usize]);
        }
    }
}

/// `n` pixels of row `y` from `x`, skipped if either side is short.
fn copy_span(texels: &[u8], w: usize, pixels: &mut [u32], stride_px: usize, [x, y, n]: [usize; 3]) {
    let src = texels.get((y * w + x) * 4..(y * w + x + n) * 4);
    let dst = pixels.get_mut(y * stride_px + x..y * stride_px + x + n);
    if let (Some(src), Some(dst)) = (src, dst) {
        copy_row(src, dst);
    }
}

fn copy_row(src: &[u8], dst: &mut [u32]) {
    for (d, s) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
        *d = u32::from_le_bytes(*s);
    }
}

fn buf(gpu: &mut Gpu, kind: MemoryKind, bytes: u64) -> Result<Buf, GpuError> {
    let heap = gpu.create_heap(&HeapDesc { kind, bytes })?;
    let base = gpu.heap_base(heap)?;
    Ok(Buf { heap, base, bytes })
}

fn ring(gpu: &mut Gpu, per_frame: u64) -> Result<(Heap, Ring), GpuError> {
    let bytes = per_frame.max(RING_GRAIN) * u64::from(FRAMES);
    let b = buf(gpu, MemoryKind::Mapped, bytes)?;
    let ring = Ring::new(b.heap, 0, b.base, bytes, FRAMES)?;
    Ok((b.heap, ring))
}

fn canvas(gpu: &mut Gpu, size: [u32; 2]) -> Result<Canvas, GpuError> {
    let usage = Usage::COLOR.with(Usage::COPY_SRC);
    let desc = TextureDesc::d2(size, Format::Bgra8Unorm, usage);
    let (bytes, _) = gpu.texture_footprint(&desc)?;
    let heap = gpu.create_heap(&HeapDesc {
        kind: MemoryKind::Textures,
        bytes,
    })?;
    let texture = gpu.create_texture(&desc, heap, 0)?;
    let readback = buf(
        gpu,
        MemoryKind::Readback,
        u64::from(size[0]) * u64::from(size[1]) * 4,
    )?;
    Ok(Canvas {
        size,
        heap,
        texture,
        readback,
    })
}

/// Which device to paint on. The GPU the compositor renders on unless
/// `STEIN_GPU` says otherwise: `0` or `off` for the software painter,
/// `software` for llvmpipe, `gpuN` for the Nth device in Vulkan's order.
/// `1`, `auto` and empty mean the default.
pub fn adapter_from_env(conn: &Connection) -> Option<Adapter> {
    let v = std::env::var("STEIN_GPU").unwrap_or_default();
    match v.as_str() {
        "0" | "off" => None,
        "" | "1" | "auto" => Some(match compositor_device(conn) {
            Some([major, minor]) => Adapter::Drm { major, minor },
            None => Adapter::Auto,
        }),
        "software" => Some(Adapter::Software),
        n => n.strip_prefix("gpu")?.parse().ok().map(Adapter::Index),
    }
}

/// The DRM node the compositor renders on, from linux-dmabuf feedback: its
/// main device, or the first tranche's target from version 6 on. Rendering
/// there means no copy between GPUs, and naming it lets stein-gpu load only
/// that device's driver. None when the compositor has no feedback (dmabuf
/// before version 4) or says nothing usable.
///
/// Runs on its own event queue, so the shell's events wait untouched.
pub fn compositor_device(conn: &Connection) -> Option<[u32; 2]> {
    let mut queue = conn.new_event_queue::<Probe>();
    let qh = queue.handle();
    let registry = conn.display().get_registry(&qh, ());
    let mut probe = Probe::default();
    queue.roundtrip(&mut probe).ok()?;
    let (name, version) = probe.dmabuf?;
    let dmabuf: ZwpLinuxDmabufV1 = registry.bind(name, version.min(5), &qh, ());
    let feedback = dmabuf.get_default_feedback(&qh, ());
    // One roundtrip normally carries the whole feedback; a few more cover a
    // compositor that splits it.
    for _ in 0..4 {
        if probe.done {
            break;
        }
        queue.roundtrip(&mut probe).ok()?;
    }
    feedback.destroy();
    dmabuf.destroy();
    let dev = probe.main.or(probe.tranche)?;
    Some([rustix::fs::major(dev), rustix::fs::minor(dev)])
}

/// What the dmabuf probe has heard so far.
#[derive(Default)]
pub struct Probe {
    /// The zwp_linux_dmabuf_v1 global and its version, at least 4.
    dmabuf: Option<(u32, u32)>,
    main: Option<u64>,
    tranche: Option<u64>,
    done: bool,
}

/// A dev_t as the protocol sends it, native endian.
fn dev_t(bytes: &[u8]) -> Option<u64> {
    Some(u64::from_ne_bytes(bytes.get(..8)?.try_into().ok()?))
}

impl Dispatch<wl_registry::WlRegistry, ()> for Probe {
    fn event(
        probe: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
            && interface == ZwpLinuxDmabufV1::interface().name
            && version >= 4
        {
            probe.dmabuf = Some((name, version));
        }
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for Probe {
    fn event(
        _: &mut Self,
        _: &ZwpLinuxDmabufV1,
        _: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for Probe {
    fn event(
        probe: &mut Self,
        _: &ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_linux_dmabuf_feedback_v1::Event;
        match event {
            Event::MainDevice { device } => probe.main = dev_t(&device),
            Event::TrancheTargetDevice { device } if probe.tranche.is_none() => {
                probe.tranche = dev_t(&device)
            }
            Event::Done => probe.done = true,
            // The format table's fd closes as the event drops.
            _ => {}
        }
    }
}

/// Paint with the GPU when there is one, the software painter otherwise.
/// A GPU that fails is dropped with a note on stderr and this frame and all
/// later ones fall back to software.
#[allow(clippy::too_many_arguments)]
pub fn paint_frame(
    gpu: &mut Option<GpuPaint>,
    blend: crate::Blend,
    bd: Backdrop,
    pixels: &mut [u32],
    stride_px: usize,
    size: [u32; 2],
    quads: &[Quad],
    atlas: &Atlas<'_>,
    regions: &[[u32; 4]],
) {
    if let Some(g) = gpu.as_mut() {
        match g.paint_on(bd, pixels, stride_px, size, quads, atlas, regions) {
            Ok(()) => return,
            Err(e) => {
                eprintln!("stein-shell: gpu painting failed, falling back to software: {e}");
                *gpu = None;
            }
        }
    }
    crate::paint::paint_regions_on(blend, bd, pixels, stride_px, quads, atlas, regions);
}

/// Whether the shell should present through the GPU this frame.
pub fn presents(gpu: &Option<GpuPaint>) -> bool {
    gpu.as_ref().is_some_and(GpuPaint::can_present)
}

/// Present `scene`'s surface `key` with the GPU, its own passes first if
/// it has any. False when there is none or it just failed, in which case
/// it is dropped with a note on stderr and the caller paints this frame in
/// software.
#[allow(clippy::too_many_arguments)]
pub fn present_frame(
    gpu: &mut Option<GpuPaint>,
    conn: &Connection,
    wl: &WlSurface,
    swap: &mut Option<Surface>,
    size: [u32; 2],
    scene: &mut dyn MultiScene,
    key: u32,
    damage: &[[u32; 4]],
) -> bool {
    let Some(g) = gpu.as_mut() else {
        return false;
    };
    match present_scene(g, conn, wl, swap, size, scene, key, damage) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("stein-shell: gpu present failed, falling back to software: {e}");
            *gpu = None;
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn present_scene(
    g: &mut GpuPaint,
    conn: &Connection,
    wl: &WlSurface,
    swap: &mut Option<Surface>,
    size: [u32; 2],
    scene: &mut dyn MultiScene,
    key: u32,
    damage: &[[u32; 4]],
) -> Result<(), PaintError> {
    let Some(p) = g.begin_present_on(conn, wl, swap, size, scene.backdrop(key))? else {
        return Ok(());
    };
    let drew = scene.draw_gpu(key, &mut g.ctx(&p.begun));
    let (pixels, asize) = scene.atlas();
    let atlas = Atlas {
        pixels,
        size: asize,
        images: scene.images(),
    };
    g.finish_present(p, drew, scene.quads(key), &atlas, damage)
}

/// Open the device [`adapter_from_env`] picks, or none, which means the
/// software painter.
pub fn open_from_env(conn: &Connection) -> Option<GpuPaint> {
    let adapter = adapter_from_env(conn)?;
    match GpuPaint::open(adapter) {
        Ok(g) => {
            let c = g.gpu().caps();
            let drivers = if c.direct {
                "its driver alone"
            } else {
                "every driver"
            };
            eprintln!(
                "stein-shell: painting on {} ({:?}), loaded {drivers}",
                c.name, c.kind
            );
            Some(g)
        }
        Err(e) => {
            eprintln!("stein-shell: no gpu ({e}), painting in software");
            None
        }
    }
}
