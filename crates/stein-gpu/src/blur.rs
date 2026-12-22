//! The blur path: a dual filter blur (Bjorge, SIGGRAPH 2015), for frosted
//! glass over whatever was drawn first.
//!
//! ```text
//! frame ──down──► 1/2 ──down──► 1/4 ──down──► 1/8 ──up──► 1/4 ──up──► 1/2  ◄── frost quads sample
//! ```
//!
//! Each step is a pass of its own drawing one triangle over the target
//! (shaders/blur.vert) that samples the level before through the texture
//! table (shaders/blur.frag). Going down takes five taps, going up eight,
//! each between texels so the linear sampler averages four for free. The
//! cost is a fraction of one full screen pass, since every level is a
//! quarter of the one above.
//!
//! The caller owns the textures and places the barriers between steps,
//! COLOR_OUT to FRAGMENT, as everywhere else in this crate.

use crate::cmd::{Attachment, Commands, Load, Pass, Store, Target};
use crate::memory::{GpuLayout, put};
use crate::pipeline::{Blend, Cull, Pipeline, RasterDesc, Spirv, Topology, spirv_words};
use crate::texture::{Format, Texture, TextureSlot};
use crate::{Gpu, GpuError, MAX_COLOR};

/// One step's push constants. 16 bytes.
///
/// ```text
/// 0  half_texel  half a texel of the target, times the spread, uv units
/// 8  slot        the level read
/// 12 up          0 going down, 1 going up
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BlurRoot {
    pub half_texel: [f32; 2],
    pub slot: TextureSlot,
    pub up: u32,
}

impl GpuLayout for BlurRoot {
    const SIZE: usize = 16;
    const ALIGN: usize = 8;
    #[inline]
    fn store(&self, out: &mut [u8]) {
        self.half_texel.store(out.get_mut(0..8).unwrap_or(&mut []));
        put(out, 8, &self.slot.0.to_le_bytes());
        put(out, 12, &self.up.to_le_bytes());
    }
}

/// Which way a step goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Down,
    Up,
}

/// The pipeline and what it was built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlurPass {
    pub pipeline: Pipeline,
    pub format: Format,
}

impl BlurPass {
    /// The pipeline from the checked in SPIR-V of shaders/blur.vert and
    /// blur.frag, writing one colour target of `format` with no blending.
    pub fn new(gpu: &mut Gpu, format: Format) -> Result<BlurPass, GpuError> {
        let vs = spirv_words(include_bytes!("../shaders/spv/blur.vert.spv"))?;
        let fs = spirv_words(include_bytes!("../shaders/spv/blur.frag.spv"))?;
        let pipeline = gpu.create_pipeline(&RasterDesc {
            vertex: Spirv {
                words: &vs,
                entry: "main",
            },
            fragment: Spirv {
                words: &fs,
                entry: "main",
            },
            topology: Topology::Triangles,
            cull: Cull::None,
            blend: Blend::Opaque,
            color: [format; MAX_COLOR],
            colors: 1,
            depth: None,
            samples: 1,
        })?;
        Ok(BlurPass { pipeline, format })
    }

    /// Record one step as a pass of its own: `from` read through its slot,
    /// `to` of `size` written whole. `spread` widens the taps, 1 is the
    /// paper's.
    pub fn record(
        &self,
        cmds: &mut Commands,
        from: TextureSlot,
        to: Texture,
        size: [u32; 2],
        step: Step,
        spread: f32,
    ) {
        if size[0] == 0 || size[1] == 0 {
            return;
        }
        let mut color = [None; MAX_COLOR];
        color[0] = Some(Attachment {
            target: Target::Texture(to),
            load: Load::DontCare,
            store: Store::Store,
        });
        cmds.begin_pass(Pass {
            color,
            depth: None,
            size,
        });
        let root = BlurRoot {
            half_texel: [0.5 * spread / size[0] as f32, 0.5 * spread / size[1] as f32],
            slot: from,
            up: u32::from(step == Step::Up),
        };
        cmds.set_pipeline(self.pipeline);
        cmds.set_viewport([0.0, 0.0, size[0] as f32, size[1] as f32]);
        cmds.set_scissor([0, 0, size[0], size[1]]);
        cmds.draw(&root, 3, 1);
        cmds.end_pass();
    }
}
