//! WGSL → Metal shading language, through `naga`.
//!
//! # Why a translator and not a second generator
//!
//! `gpu::d3d9::wgsl` already produces the module for a pipeline key: the
//! fixed-function state is baked into the source, and a `Create*Shader`
//! translation is appended as a body. Producing Metal shading language
//! *directly* would mean a second generator for every branch of that state, so
//! the module stays WGSL and this module translates it. `naga` is a pure-Rust
//! translator, which is what keeps the host free of C dependencies
//! (`cargo tree --workspace -i cc` stays empty) and every Metal call inside
//! `safe-metal`.
//!
//! # Bounds checks: the reason this goes through naga at all
//!
//! A generated shader reads the constant files with a *dynamic* register index
//! (`vs_c[c0]`, `ps_c[ps_0]`), and a programmable pixel shader samples a texture
//! coordinate it computes. WGSL makes an out-of-range array access a dynamic
//! error, but Metal's compiler happily emits a load past the end of the uniform
//! block — a GPU fault the CPU never sees, in a crate whose whole point is that
//! shaders cannot read out of bounds. So every access kind asks naga for a
//! checked lowering:
//!
//! - **`index` and `buffer` → [`BoundsCheckPolicy::ReadZeroSkipWrite`].** A
//!   read of an unset constant register is `0` on D3D9 as well
//!   (`SetVertexShaderConstantF` leaves the register zero), so the checked
//!   answer is the semantically right one, not merely a safe one.
//! - **`image_load` → `ReadZeroSkipWrite`.** An out-of-range `textureLoad`
//!   yields transparent black, which is the value the CPU sampler returns for
//!   an unbound or out-of-range stage. `Restrict` would instead pick some
//!   in-range texel — a wrong colour that hides a translator bug behind a
//!   plausible pixel.
//! - **`binding_array`** has no binding arrays in these modules; the policy is
//!   set to the same value so an accidental one cannot be unchecked.
//!
//! There is no policy for `ImageStore` because Metal already discards
//! out-of-bounds stores; these shaders have no storage images anyway.
//!
//! # Binding indices
//!
//! naga numbers each argument space from zero per entry point, which would put
//! the uniform block at `[[buffer(0)]]` — the same slot Metal uses for vertex
//! buffer 0 (`safe_metal::pipeline::VertexBufferLayout::new(0, stride)`). The
//! per-entry-point map therefore states every index explicitly, and the
//! constants below are the contract `render.rs` binds with.

use naga::back::msl;
use naga::valid::{ValidationFlags, Validator};

/// The buffer slot the uniform block lives in, in both the vertex and the
/// fragment stage.
///
/// Above Metal's 31-slot range would be an error; 16 is far from both the
/// vertex buffer at 0 and the texture/sampler slots, and the same in both
/// stages because the block is declared `var<uniform>` and read by either.
pub(crate) const UNIFORM_BUFFER_INDEX: u32 = 16;

/// The first texture slot: `t0..t3` become `[[texture(0..3)]]`.
pub(crate) const TEXTURE_BASE_INDEX: u32 = 0;

/// The first sampler slot: `s0..s3` become `[[sampler(0..3)]]`.
pub(crate) const SAMPLER_BASE_INDEX: u32 = 0;

/// The WGSL binding numbers (`wgsl::UNIFORMS`) this module maps.
const UNIFORM_BINDING: u32 = 0;
const TEXTURE_BINDING_BASE: u32 = 1;
const SAMPLER_BINDING_BASE: u32 = 5;

/// The number of texture and sampler slots the generated WGSL declares.
const SAMPLER_SLOTS: u32 = 4;

/// A translated module: the source Metal compiles, plus the names its two entry
/// points came out as.
#[derive(Debug, Clone)]
pub(crate) struct Translated {
    /// Metal shading language source with both entry points.
    pub source: String,
    /// The vertex entry point's name in `source`.
    pub vertex_function: String,
    /// The fragment entry point's name in `source`.
    pub fragment_function: String,
}

/// Translate one generated WGSL module to Metal shading language.
///
/// # Errors
///
/// The WGSL did not parse, the module did not validate, or naga refused to
/// write it (a resource with no binding in the map, or a construct the Metal
/// backend cannot express). The string names the stage that failed: a caller
/// reports it as "the GPU path does not model this shader" and the device falls
/// back to the CPU renderer, which is why the message has to be readable.
pub(crate) fn translate(wgsl: &str) -> Result<Translated, String> {
    let module = naga::front::wgsl::parse_str(wgsl)
        .map_err(|error| format!("WGSL parse: {}", error.emit_to_string(wgsl)))?;
    // Metal's capability set, so a future feature reaches this module if and
    // only if the backend can emit it. `ValidationFlags::all()` keeps the
    // module-usage checks (an unused error type, say) loud instead of silent.
    let info = Validator::new(ValidationFlags::all(), msl::supported_capabilities())
        .validate(&module)
        .map_err(|error| format!("WGSL validation: {error:?}"))?;
    let options = msl::Options {
        // MSL 1.2 is the floor Apple Silicon supports and covers everything
        // these modules emit (no MSAA resolve, no argument buffers, no
        // indirect command buffers).
        lang_version: (1, 2),
        per_entry_point_map: entry_point_map()?,
        // Not `fake_missing_bindings`: the map below is exhaustive by
        // construction, so a missing binding is a bug here and must be an
        // error rather than source that fails inside Metal's compiler.
        fake_missing_bindings: false,
        bounds_check_policies: naga::proc::BoundsCheckPolicies {
            index: naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite,
            buffer: naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite,
            image_load: naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite,
            binding_array: naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite,
        },
        ..msl::Options::default()
    };
    let pipeline_options = msl::PipelineOptions::default();
    let (source, translation) = msl::write_string(&module, &info, &options, &pipeline_options)
        .map_err(|error| format!("Metal shading language output: {error:?}"))?;
    let name_of = |wanted: naga::ShaderStage| -> Result<String, String> {
        module
            .entry_points
            .iter()
            .position(|entry| entry.stage == wanted)
            .and_then(|index| translation.entry_point_names.get(index).cloned())
            .transpose()
            .ok()
            .flatten()
            // The entry point names come back in `module.entry_points` order and
            // naga reports each one; a stage the module does not have is the
            // only way to get here, and a module without both stages cannot
            // build a render pipeline.
            .ok_or_else(|| format!("the module has no {wanted:?} entry point"))
    };
    Ok(Translated {
        vertex_function: name_of(naga::ShaderStage::Vertex)?,
        fragment_function: name_of(naga::ShaderStage::Fragment)?,
        source,
    })
}

/// One Metal argument slot, refusing an index Metal's `u8` slot cannot name.
///
/// The indices here are constants far below Metal's 31-slot limit, so the error
/// is unreachable in practice; it exists so the conversion has no `as`.
fn arg_slot(index: u32) -> Result<msl::Slot, String> {
    msl::Slot::try_from(index)
        .map_err(|_| format!("Metal argument slot {index} does not fit a slot index"))
}

/// The binding map every entry point gets: WGSL group 0's bindings, numbered so
/// the uniform cannot collide with vertex buffer 0.
fn entry_point_map() -> Result<msl::EntryPointResourceMap, String> {
    let mut bindings = msl::BindingMap::default();
    let mut target = msl::BindTarget {
        buffer: Some(arg_slot(UNIFORM_BUFFER_INDEX)?),
        ..msl::BindTarget::default()
    };
    bindings.insert(
        naga::ResourceBinding {
            group: 0,
            binding: UNIFORM_BINDING,
        },
        target,
    );
    for slot in 0..SAMPLER_SLOTS {
        target = msl::BindTarget {
            texture: Some(arg_slot(TEXTURE_BASE_INDEX.saturating_add(slot))?),
            ..msl::BindTarget::default()
        };
        bindings.insert(
            naga::ResourceBinding {
                group: 0,
                binding: TEXTURE_BINDING_BASE.saturating_add(slot),
            },
            target,
        );
        target = msl::BindTarget {
            sampler: Some(msl::BindSamplerTarget::Resource(arg_slot(
                SAMPLER_BASE_INDEX.saturating_add(slot),
            )?)),
            ..msl::BindTarget::default()
        };
        bindings.insert(
            naga::ResourceBinding {
                group: 0,
                binding: SAMPLER_BINDING_BASE.saturating_add(slot),
            },
            target,
        );
    }
    // Both stages read the same resources with the same indices: the map is
    // per entry point only because naga's API is, not because they differ.
    let resources = msl::EntryPointResources {
        resources: bindings,
        immediates_buffer: None,
        ..msl::EntryPointResources::default()
    };
    let mut map = msl::EntryPointResourceMap::default();
    map.insert("vs_main".to_string(), resources.clone());
    map.insert("fs_main".to_string(), resources);
    Ok(map)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
mod tests {
    use super::{TEXTURE_BASE_INDEX, UNIFORM_BUFFER_INDEX, translate};

    /// The smallest module the generator's shape allows: the uniform block, the
    /// four texture and sampler slots, and both entry points.
    fn module(body: &str) -> String {
        format!(
            "{uniforms}\n@vertex\nfn vs_main(@location(0) position: vec4<f32>) -> @builtin(position) vec4<f32> {{\n    return position;\n}}\n\n@fragment\nfn fs_main() -> @location(0) vec4<f32> {{\n{body}\n}}\n",
            uniforms = crate::gpu::d3d9::wgsl::uniform_block(true),
        )
    }

    /// The translation states its binding indices, so the uniform block cannot
    /// land in Metal's vertex-buffer-0 slot.
    ///
    /// The body reads the block: naga emits an argument only for a resource the
    /// stage actually uses, and a module that ignores it would pass this test
    /// without ever showing the index.
    #[test]
    fn the_uniform_block_gets_its_own_buffer_slot() {
        let translated = translate(&module(
            "    return u.wvp[0] + textureSample(t0, s0, vec2<f32>(0.5, 0.5));",
        ))
        .expect("translation");
        assert!(
            translated.source.contains(&format!(
                "constant Uniforms& u [[buffer({UNIFORM_BUFFER_INDEX})]]"
            )),
            "the uniform block must be bound above the vertex buffer slots:\n{}",
            translated.source
        );
        assert_eq!(translated.vertex_function, "vs_main");
        assert_eq!(translated.fragment_function, "fs_main");
        // Texture slot 0 is `t0`'s slot: the first stage texture.
        assert!(
            translated.source.contains("[[texture(0)]]"),
            "the first stage texture must be mapped explicitly:\n{}",
            translated.source
        );
        assert!(
            translated.source.contains("[[sampler(0)]]"),
            "the first sampler must be mapped explicitly:\n{}",
            translated.source
        );
        assert_eq!(TEXTURE_BASE_INDEX, 0);
    }

    /// A dynamic index into the constant file is where an unchecked translation
    /// would read past the uniform block. The generated MSL must carry the check
    /// naga was asked for.
    #[test]
    fn a_dynamic_constant_index_is_bounds_checked() {
        let source = module("    let index = u32(u.alpha_ref) & 3u;\n    return u.vs_c[index];");
        let translated = translate(&source).expect("translation");
        // `ReadZeroSkipWrite` lowers the read to `index < 256 ? vs_c.inner[index]
        // : {}`; `Unchecked` emits a bare `u.vs_c.inner[index]`.
        assert!(
            translated.source.contains("< 256 ? u.vs_c.inner[index]"),
            "a dynamic uniform index must be guarded by the array's extent:\n{}",
            translated.source
        );
    }

    /// A module the front end rejects must be an error with the stage named,
    /// never a panic and never source Metal would compile into garbage.
    #[test]
    fn invalid_wgsl_is_an_error() {
        let error =
            translate("@vertex fn vs_main() -> @builtin(position) vec4<f32> { return oops; }")
                .expect_err("undefined identifier");
        assert!(error.contains("WGSL parse"), "got {error}");
    }
}
