//! Shader IR → `naga::Module` → Metal shading language.
//!
//! # Why Naga is the last hop
//!
//! The D3D9 renderer already translates through Naga
//! (`crate::gpu::d3d9::msl`), and Naga's Metal backend is the only part of the
//! stack that knows Metal's argument rules, its `[[user(locnN)]]` /
//! `[[color(N)]]` bindings, and the MSL syntax for every operation the IR can
//! express. Building a `naga::Module` directly — rather than generating a WGSL
//! string and parsing it back — keeps the failure mode a typed validation error
//! instead of a syntax error inside Metal's compiler.
//!
//! # Values are bit patterns, and so is the Metal source
//!
//! [`super::ir`] says a value is four 32-bit lanes interpreted as `f32`. Every
//! integer operation therefore lowers to `Expression::As { convert: false }` (an
//! `as_type<uint4>` on the Metal side), never to a numeric conversion, so a
//! shader that writes `0x3F80_0000` and reads it back as an integer sees the
//! integer it wrote. Comparisons are the one case where the *result* is an
//! integer: `equal(a, b)` yields `bool4`, while SM 4 compares yield all-ones or
//! all-zeroes, so the lowering selects between `0xFFFF_FFFF` and `0` and then
//! bitcasts that.
//!
//! # Bounds checks: every access kind is checked
//!
//! A guest shader indexes a constant buffer with a value it computed, and an
//! out-of-range register is a GPU fault the CPU never sees. Naga's
//! `BoundsCheckPolicy::ReadZeroSkipWrite` lowers `cb[index]` to
//! `index < N ? cb.inner[index] : 0`, which is both safe and the value D3D
//! promises for an unset constant register. `Restrict` would instead pick an
//! in-range slot — a plausible-looking wrong number that hides a translator bug.
//! All four policies (`index`, `buffer`, `image_load`, `binding_array`) are set
//! for that reason; image *stores* need no policy because Metal already discards
//! out-of-bounds writes.
//!
//! # Bindings are planned, not discovered
//!
//! Naga numbers each argument space from zero per entry point, which would put a
//! constant buffer at `[[buffer(0)]]` — the slot Metal uses for vertex buffer 0.
//! So [`plan_bindings`] assigns every resource an explicit Metal slot first (see
//! the table in [`super`]'s module docs), gives each a `(group, binding)` pair in
//! declaration order, and hands Naga the complete `EntryPointResourceMap`.
//! `fake_missing_bindings` stays off: an unplanned resource must be an error
//! here, not source that fails inside Metal's compiler.

use naga::Module;
use naga::back::msl;
use naga::valid::{ValidationFlags, Validator};

use super::ir::ShaderModule;
use super::{ShaderError, TranslateOptions, TranslatedShader};

mod bindings;
mod builder;
mod double;
mod ops;
mod types;

use bindings::{entry_point_map, plan_bindings};
use builder::build_entry_point;
use types::{Types, declare_resources};

/// Lower a decoded shader into Metal shading language.
///
/// # Errors
///
/// The stage has no Metal counterpart, the IR did not lower to a valid module (a
/// Naga validation error names the rule), or Naga refused to write Metal source.
pub(crate) fn translate(
    module: &ShaderModule,
    options: &TranslateOptions,
) -> Result<TranslatedShader, ShaderError> {
    let stage = module.stage.naga()?;
    let entry_point = options
        .entry_point
        .clone()
        .unwrap_or_else(|| "main".to_string());

    let plan = plan_bindings(module);
    let mut naga_module = Module::default();
    let types = Types::new(&mut naga_module.types);
    let globals = declare_resources(
        &plan,
        &types,
        &mut naga_module,
        module.uav_words,
        &module.immediate_constants,
    );
    let function = build_entry_point(
        module,
        &types,
        &globals,
        &mut naga_module.types,
        &mut naga_module.functions,
        stage,
    )?;
    // Naga reserves a workgroup size for compute entry points; every other
    // stage must declare none, or validation refuses the module.
    let workgroup_size = if stage == naga::ShaderStage::Compute {
        module.thread_group
    } else {
        [0, 0, 0]
    };
    naga_module.entry_points.push(naga::EntryPoint {
        name: entry_point.clone(),
        stage,
        early_depth_test: None,
        workgroup_size,
        workgroup_size_overrides: None,
        function,
        mesh_info: None,
        task_payload: None,
        incoming_ray_payload: None,
    });

    let info = Validator::new(ValidationFlags::all(), msl::supported_capabilities())
        .validate(&naga_module)
        .map_err(|error| ShaderError::Lowering {
            // The shader model makes a validation error actionable: "SM 5.1
            // module rejected" says which bytecode to look at.
            what: format!(
                "validation of the SM {}.{} module: {error:?}",
                module.model.0, module.model.1
            ),
        })?;

    let msl_options = msl::Options {
        lang_version: options.msl_version,
        per_entry_point_map: entry_point_map(&plan, &entry_point)?,
        // Not `fake_missing_bindings`: the map above is exhaustive by
        // construction, so a missing binding is a bug here and must be an
        // error, not source that fails inside Metal's compiler.
        fake_missing_bindings: false,
        bounds_check_policies: naga::proc::BoundsCheckPolicies {
            index: naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite,
            buffer: naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite,
            image_load: naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite,
            binding_array: naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite,
        },
        ..msl::Options::default()
    };
    let (msl_source, translation) = msl::write_string(
        &naga_module,
        &info,
        &msl_options,
        &msl::PipelineOptions::default(),
    )
    .map_err(|error| ShaderError::Lowering {
        what: format!("Metal shading language output: {error:?}"),
    })?;
    // Naga reports an entry point it could not bind by leaving the function out
    // of the source entirely, so a translation that "succeeded" can be missing
    // the shader. Refuse it here rather than hand back source Metal would fail
    // to link.
    for outcome in &translation.entry_point_names {
        if let Err(error) = outcome {
            return Err(ShaderError::Lowering {
                what: format!("Metal binding of the entry point: {error:?}"),
            });
        }
    }

    Ok(TranslatedShader {
        msl_source,
        entry_point,
        stage: module.stage,
        inputs: module.inputs.clone(),
        outputs: module.outputs.clone(),
        bindings: plan.map,
        // Kept because the D3D11 layer lowers a geometry shader *and* the vertex
        // shader it pairs with a second time, into the compute kernels of its
        // pre-pass, and that lowering works on this IR.
        module: module.clone(),
    })
}
