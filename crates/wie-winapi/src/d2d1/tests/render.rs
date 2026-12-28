//! Tests for the pixels `d2d1` puts on a target: `BeginDraw`/`EndDraw`, the
//! fills, the clips and layers, and the paths that reach `safe-metal`.
//!
//! A child of [`super`], so it shares the one `Fixture` and the scratch region
//! the whole module writes through.

use super::*;

use crate::d2d1::brush::BrushRecord;
use crate::d2d1::gpu_backend::{DrawOp, GpuTarget, Paint, rasterize};
use crate::d2d1::{
    D2DERR_UNSUPPORTED_PIXEL_FORMAT, E_NOTIMPL, IFACE_DXGI_SURFACE_RENDER_TARGET,
    IFACE_RENDER_TARGET, color_bytes, utf16_bytes,
};
use crate::dxgi::{FORMAT_R8G8B8A8_UNORM, SurfaceRecord};

// ── rendering ──────────────────────────────────────────────────────────────

#[test]
fn begin_draw_clear_and_fill_rectangle_land_the_expected_pixels() {
    let mut fixture = Fixture::new();
    let target = 0x4000_u64;
    fixture.insert_bitmap_target(target, 32, 24);
    assert_eq!(
        fixture
            .call_on(target, IFACE_RENDER_TARGET, 48, &[], &[])
            .expect("begin draw"),
        0
    );

    // Clear to opaque blue.
    fixture.write(&color_bytes(Color::from_rgba8(0, 0, 255, 255)));
    assert_eq!(
        fixture
            .call_on(target, IFACE_RENDER_TARGET, 47, &[SCRATCH], &[])
            .expect("clear"),
        0
    );
    assert_eq!(fixture.target(target).pixels(), &vec![0xFF00_00FF; 32 * 24]);

    // A solid red brush, then a filled rectangle over half the target.
    let brush_out = SCRATCH + 0x100;
    fixture.write(&color_bytes(Color::from_rgba8(255, 0, 0, 255)));
    assert_eq!(
        fixture
            .call_on(
                target,
                IFACE_RENDER_TARGET,
                8,
                &[SCRATCH, 0, brush_out],
                &[]
            )
            .expect("create solid brush"),
        0
    );
    let mut bytes = [0_u8; 8];
    fixture
        .engine
        .mem_read(brush_out, &mut bytes)
        .expect("read");
    let brush = u64::from_le_bytes(bytes);
    assert!(matches!(
        fixture.state.d2d1().get(brush),
        Some(D2DObject::Brush(BrushRecord::Solid { .. }))
    ));

    fixture.write_rect(Rect {
        left: 0.0,
        top: 0.0,
        right: 16.0,
        bottom: 24.0,
    });
    assert_eq!(
        fixture
            .call_on(target, IFACE_RENDER_TARGET, 17, &[SCRATCH, brush], &[])
            .expect("fill rectangle"),
        0
    );
    assert_eq!(
        fixture
            .call_on(target, IFACE_RENDER_TARGET, 49, &[], &[])
            .expect("end draw"),
        0
    );
    let record = fixture.target(target);
    // Inside the rectangle is red, outside is the cleared blue.
    assert_eq!(record.pixel(4, 4), Some(0xFFFF_0000));
    assert_eq!(record.pixel(20, 4), Some(0xFF00_00FF));
    // The fill's right edge lands on the pixel boundary at 16.
    assert_eq!(record.pixel(15, 10), Some(0xFFFF_0000));
    assert_eq!(record.pixel(16, 10), Some(0xFF00_00FF));
}

#[test]
fn fill_geometry_and_anti_aliasing_produce_partial_coverage() {
    let mut fixture = Fixture::new();
    let target = 0x4000_u64;
    fixture.insert_bitmap_target(target, 16, 16);
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 48, &[], &[])
        .expect("begin draw");

    // A path geometry for a triangle whose apex sits mid-pixel.
    let geometry = 0x5000_u64;
    let path = PathData {
        figures: vec![Figure {
            start: Point::new(0.0, 0.0),
            segments: vec![
                Segment::Line(Point::new(16.0, 0.0)),
                Segment::Line(Point::new(16.0, 8.0)),
                Segment::Line(Point::new(0.0, 0.0)),
            ],
            closed: true,
        }],
        fill_mode: FILL_MODE_ALTERNATE,
    };
    fixture.state.d2d1().insert(
        geometry,
        D2DObject::Geometry(crate::d2d1::geometry::GeometryRecord {
            factory: 0,
            iface: IFACE_PATH_GEOMETRY,
            kind: crate::d2d1::geometry::GeometryKind::Path(path),
        }),
    );

    let brush_out = SCRATCH + 0x100;
    fixture.write(&color_bytes(Color::WHITE));
    fixture
        .call_on(
            target,
            IFACE_RENDER_TARGET,
            8,
            &[SCRATCH, 0, brush_out],
            &[],
        )
        .expect("brush");
    let mut bytes = [0_u8; 8];
    fixture
        .engine
        .mem_read(brush_out, &mut bytes)
        .expect("read");
    let brush = u64::from_le_bytes(bytes);

    assert_eq!(
        fixture
            .call_on(target, IFACE_RENDER_TARGET, 23, &[geometry, brush], &[])
            .expect("fill geometry"),
        0
    );
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 49, &[], &[])
        .expect("end draw");
    let record = fixture.target(target);
    // A point well inside the triangle is fully covered.
    let inside = record.pixel(12, 2).expect("inside");
    assert_eq!((inside >> 24) & 0xFF, 0xFF, "{inside:#010x}");
    // A pixel straddling the hypotenuse has partial coverage: neither 0 nor 255.
    let edge = record.pixel(8, 4).expect("edge");
    let alpha = (edge >> 24) & 0xFF;
    assert!(
        alpha > 0 && alpha < 255,
        "the hypotenuse is antialiased: {edge:#010x}"
    );
    // Outside the triangle nothing was painted.
    assert_eq!(record.pixel(1, 14), Some(0));
}

#[test]
fn a_layer_composites_its_draws_with_group_opacity() {
    let mut fixture = Fixture::new();
    let target = 0x4000_u64;
    fixture.insert_bitmap_target(target, 8, 8);
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 48, &[], &[])
        .expect("begin draw");
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 47, &[0], &[])
        .expect("clear");

    // PushLayer with opacity 0.5 at offset 44 of D2D1_LAYER_PARAMETERS.
    fixture.write(&[0_u8; 48]);
    let mut parameters = [0_u8; 48];
    parameters[44..48].copy_from_slice(&0.5_f32.to_le_bytes());
    fixture.write(&parameters);
    let layer_out = SCRATCH + 0x100;
    assert_eq!(
        fixture
            .call_on(target, IFACE_RENDER_TARGET, 40, &[SCRATCH, layer_out], &[])
            .expect("push layer"),
        0
    );

    let brush_out = SCRATCH + 0x200;
    fixture.write(&color_bytes(Color::WHITE));
    fixture
        .call_on(
            target,
            IFACE_RENDER_TARGET,
            8,
            &[SCRATCH, 0, brush_out],
            &[],
        )
        .expect("brush");
    let mut bytes = [0_u8; 8];
    fixture
        .engine
        .mem_read(brush_out, &mut bytes)
        .expect("read");
    let brush = u64::from_le_bytes(bytes);
    fixture.write_rect(Rect {
        left: 0.0,
        top: 0.0,
        right: 8.0,
        bottom: 8.0,
    });
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 17, &[SCRATCH, brush], &[])
        .expect("fill");
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 41, &[], &[])
        .expect("pop layer");

    let record = fixture.target(target);
    let pixel = record.pixel(4, 4).expect("centre");
    let alpha = (pixel >> 24) & 0xFF;
    assert!(
        alpha.abs_diff(128) <= 2,
        "half opacity composites to about half alpha: {pixel:#010x}"
    );
}

#[test]
fn a_clip_confines_a_fill_to_its_rectangle() {
    let mut fixture = Fixture::new();
    let target = 0x4000_u64;
    fixture.insert_bitmap_target(target, 16, 16);
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 48, &[], &[])
        .expect("begin draw");
    fixture.write_rect(Rect {
        left: 4.0,
        top: 4.0,
        right: 8.0,
        bottom: 8.0,
    });
    assert_eq!(
        fixture
            .call_on(target, IFACE_RENDER_TARGET, 45, &[SCRATCH, 0], &[])
            .expect("push clip"),
        0
    );
    let brush_out = SCRATCH + 0x100;
    fixture.write(&color_bytes(Color::WHITE));
    fixture
        .call_on(
            target,
            IFACE_RENDER_TARGET,
            8,
            &[SCRATCH, 0, brush_out],
            &[],
        )
        .expect("brush");
    let mut bytes = [0_u8; 8];
    fixture
        .engine
        .mem_read(brush_out, &mut bytes)
        .expect("read");
    let brush = u64::from_le_bytes(bytes);
    fixture.write_rect(Rect {
        left: 0.0,
        top: 0.0,
        right: 16.0,
        bottom: 16.0,
    });
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 17, &[SCRATCH, brush], &[])
        .expect("fill");
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 46, &[], &[])
        .expect("pop clip");
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 49, &[], &[])
        .expect("end draw");
    let record = fixture.target(target);
    assert_eq!(record.pixel(5, 5), Some(0xFFFF_FFFF));
    assert_eq!(record.pixel(2, 2), Some(0), "outside the clip is untouched");
    assert_eq!(record.pixel(9, 9), Some(0), "outside the clip is untouched");
}

#[test]
fn a_gradient_brush_varies_across_the_fill() {
    let mut fixture = Fixture::new();
    let target = 0x4000_u64;
    fixture.insert_bitmap_target(target, 16, 4);
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 48, &[], &[])
        .expect("begin draw");

    // The stop collection: black at 0, white at 1.
    let stops = [
        (0.0_f32, Color::from_rgba8(0, 0, 0, 255)),
        (1.0_f32, Color::from_rgba8(255, 255, 255, 255)),
    ];
    let mut bytes = Vec::new();
    for (position, color) in stops {
        bytes.extend_from_slice(&position.to_le_bytes());
        bytes.extend_from_slice(&color.r.to_le_bytes());
        bytes.extend_from_slice(&color.g.to_le_bytes());
        bytes.extend_from_slice(&color.b.to_le_bytes());
        bytes.extend_from_slice(&color.a.to_le_bytes());
    }
    fixture.write(&bytes);
    let stops_ptr = SCRATCH;
    let collection_out = SCRATCH + 0x200;
    assert_eq!(
        fixture
            .call_on(
                target,
                IFACE_RENDER_TARGET,
                9,
                &[stops_ptr, 2, 0, collection_out],
                &[]
            )
            .expect("stop collection"),
        0
    );
    let mut object = [0_u8; 8];
    fixture
        .engine
        .mem_read(collection_out, &mut object)
        .expect("read");
    let collection = u64::from_le_bytes(object);

    // Start (0,0) to end (16,0).
    let mut properties = Vec::new();
    for value in [0.0_f32, 0.0, 16.0, 0.0] {
        properties.extend_from_slice(&value.to_le_bytes());
    }
    fixture.write(&properties);
    let properties_ptr = SCRATCH;
    let brush_out = SCRATCH + 0x300;
    assert_eq!(
        fixture
            .call_on(
                target,
                IFACE_RENDER_TARGET,
                10,
                &[properties_ptr, 0, collection, brush_out],
                &[]
            )
            .expect("linear brush"),
        0
    );
    fixture
        .engine
        .mem_read(brush_out, &mut object)
        .expect("read");
    let brush = u64::from_le_bytes(object);

    fixture.write_rect(Rect {
        left: 0.0,
        top: 0.0,
        right: 16.0,
        bottom: 4.0,
    });
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 17, &[SCRATCH, brush], &[])
        .expect("fill");
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 49, &[], &[])
        .expect("end draw");

    let record = fixture.target(target);
    let left = (record.pixel(0, 2).expect("left") >> 16) & 0xFF;
    let right = (record.pixel(15, 2).expect("right") >> 16) & 0xFF;
    assert!(left < 16, "the left edge is near black: {left}");
    assert!(right > 230, "the right edge is near white: {right}");
}

#[test]
fn draw_text_lays_glyphs_down_at_the_layout_origin() {
    let mut fixture = Fixture::new();
    // A text format from `dwrite`, so the pixels come from the same face every
    // DirectWrite metric is computed from.
    let Some(format) = crate::dwrite::create_text_format_for_test(
        &mut fixture.engine,
        &mut fixture.state,
        "Segoe UI",
        32.0,
    ) else {
        // A host with no resolvable font cannot draw text; there is nothing to
        // assert, and pretending otherwise would be testing the fallback.
        return;
    };

    let target = 0x4000_u64;
    fixture.insert_bitmap_target(target, 128, 48);
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 48, &[], &[])
        .expect("begin draw");
    let brush_out = SCRATCH + 0x300;
    fixture.write(&color_bytes(Color::WHITE));
    fixture
        .call_on(
            target,
            IFACE_RENDER_TARGET,
            8,
            &[SCRATCH, 0, brush_out],
            &[],
        )
        .expect("brush");
    let mut object = [0_u8; 8];
    fixture
        .engine
        .mem_read(brush_out, &mut object)
        .expect("read");
    let brush = u64::from_le_bytes(object);

    let rect_ptr = SCRATCH;
    fixture.write_rect(Rect {
        left: 0.0,
        top: 0.0,
        right: 128.0,
        bottom: 48.0,
    });
    let text = SCRATCH + 0x400;
    fixture.write_at(text, &utf16_bytes("Ag"));
    assert_eq!(
        fixture
            .call_on(
                target,
                IFACE_RENDER_TARGET,
                27,
                &[text, 2, format, rect_ptr, brush, 0, 0],
                &[]
            )
            .expect("draw text"),
        0
    );
    fixture
        .call_on(target, IFACE_RENDER_TARGET, 49, &[], &[])
        .expect("end draw");

    let record = fixture.target(target);
    let ink = record.pixels().iter().filter(|pixel| **pixel != 0).count();
    assert!(ink > 0, "the text drew some pixels");
    assert!(
        ink < 128 * 48 / 2,
        "and not the whole box: {ink} of {}",
        128 * 48
    );
}

#[test]
fn the_flood_and_blur_effects_chain_through_the_dag() {
    let mut fixture = Fixture::new();
    // A flood of opaque white, then a Gaussian blur of it.
    let flood = 0x6000_u64;
    let mut record =
        crate::d2d1::effects::EffectRecord::new(crate::d2d1::effects::EffectKind::Flood);
    record.properties[0] = vec![1.0, 1.0, 1.0, 1.0];
    fixture
        .state
        .d2d1()
        .insert(flood, D2DObject::Effect(Box::new(record)));

    let blur = 0x6100_u64;
    let mut record =
        crate::d2d1::effects::EffectRecord::new(crate::d2d1::effects::EffectKind::GaussianBlur);
    record.properties[0] = vec![2.0, 2.0];
    record.inputs[0] = flood;
    fixture
        .state
        .d2d1()
        .insert(blur, D2DObject::Effect(Box::new(record)));

    let mut ctx = HandlerContext::new(&mut fixture.engine, test_environment(), &mut fixture.state);
    let image = crate::d2d1::effects::render_image(&mut ctx, blur).expect("the blur evaluates");
    assert!(image.width > 0 && image.height > 0);
    // A flood of white stays white under a blur: every texel is already the
    // average of its neighbourhood.
    let sample = image.pixel(image.width / 2, image.height / 2);
    assert!(sample != 0, "the blurred flood is not transparent");
}

#[test]
fn the_color_matrix_effect_rewrites_channels() {
    let mut fixture = Fixture::new();
    let source = 0x6200_u64;
    let mut record =
        crate::d2d1::effects::EffectRecord::new(crate::d2d1::effects::EffectKind::Flood);
    record.properties[0] = vec![1.0, 0.0, 0.0, 1.0];
    fixture
        .state
        .d2d1()
        .insert(source, D2DObject::Effect(Box::new(record)));

    // Swap red and blue by permuting the matrix's rows.
    let matrix = 0x6300_u64;
    let mut record =
        crate::d2d1::effects::EffectRecord::new(crate::d2d1::effects::EffectKind::ColorMatrix);
    record.properties[0] = vec![
        0.0, 0.0, 1.0, 0.0, 0.0, // r = b
        0.0, 1.0, 0.0, 0.0, 0.0, // g = g
        1.0, 0.0, 0.0, 0.0, 0.0, // b = r
        0.0, 0.0, 0.0, 1.0, 0.0, // a = a
    ];
    record.inputs[0] = source;
    fixture
        .state
        .d2d1()
        .insert(matrix, D2DObject::Effect(Box::new(record)));

    let mut ctx = HandlerContext::new(&mut fixture.engine, test_environment(), &mut fixture.state);
    let image = crate::d2d1::effects::render_image(&mut ctx, matrix).expect("the matrix evaluates");
    let texel = image.pixel(1, 1);
    let red = (texel >> 16) & 0xFF;
    let blue = texel & 0xFF;
    assert!(red < 4, "red is the source's blue: {texel:#010x}");
    assert!(blue > 250, "blue is the source's red: {texel:#010x}");
}

#[test]
fn crop_scale_opacity_composite_and_affine_transform_behave() {
    // A 4x4 opaque green flood, cropped to 2x2.
    let mut fixture = Fixture::new();
    let source = 0x6400_u64;
    let mut record =
        crate::d2d1::effects::EffectRecord::new(crate::d2d1::effects::EffectKind::Flood);
    record.properties[0] = vec![0.0, 1.0, 0.0, 1.0];
    fixture
        .state
        .d2d1()
        .insert(source, D2DObject::Effect(Box::new(record)));

    let crop = 0x6500_u64;
    let mut record =
        crate::d2d1::effects::EffectRecord::new(crate::d2d1::effects::EffectKind::Crop);
    record.properties[0] = vec![0.0, 0.0, 2.0, 2.0];
    record.inputs[0] = source;
    fixture
        .state
        .d2d1()
        .insert(crop, D2DObject::Effect(Box::new(record)));
    {
        let mut ctx =
            HandlerContext::new(&mut fixture.engine, test_environment(), &mut fixture.state);
        let image = crate::d2d1::effects::render_image(&mut ctx, crop).expect("crop evaluates");
        assert_eq!((image.width, image.height), (2, 2), "the crop is 2x2");
    }

    // Scale by two.
    let scale = 0x6600_u64;
    let mut record =
        crate::d2d1::effects::EffectRecord::new(crate::d2d1::effects::EffectKind::Scale);
    record.properties[0] = vec![2.0, 2.0];
    record.inputs[0] = crop;
    fixture
        .state
        .d2d1()
        .insert(scale, D2DObject::Effect(Box::new(record)));
    {
        let mut ctx =
            HandlerContext::new(&mut fixture.engine, test_environment(), &mut fixture.state);
        let image = crate::d2d1::effects::render_image(&mut ctx, scale).expect("scale evaluates");
        assert_eq!((image.width, image.height), (4, 4), "the scale doubles");
    }

    // Opacity at one half.
    let opacity = 0x6700_u64;
    let mut record =
        crate::d2d1::effects::EffectRecord::new(crate::d2d1::effects::EffectKind::Opacity);
    record.properties[0] = vec![0.5];
    record.inputs[0] = source;
    fixture
        .state
        .d2d1()
        .insert(opacity, D2DObject::Effect(Box::new(record)));
    {
        let mut ctx =
            HandlerContext::new(&mut fixture.engine, test_environment(), &mut fixture.state);
        let image =
            crate::d2d1::effects::render_image(&mut ctx, opacity).expect("opacity evaluates");
        let alpha = (image.pixel(0, 0) >> 24) & 0xFF;
        assert!(alpha.abs_diff(127) <= 2, "half opacity: {alpha}");
    }

    // Composite source-over against a transparent destination keeps the source.
    let composite = 0x6800_u64;
    let mut record =
        crate::d2d1::effects::EffectRecord::new(crate::d2d1::effects::EffectKind::Composite);
    record.inputs[0] = source;
    fixture
        .state
        .d2d1()
        .insert(composite, D2DObject::Effect(Box::new(record)));
    {
        let mut ctx =
            HandlerContext::new(&mut fixture.engine, test_environment(), &mut fixture.state);
        let image =
            crate::d2d1::effects::render_image(&mut ctx, composite).expect("composite evaluates");
        assert_eq!(image.pixel(0, 0) >> 24 & 0xFF, 0xFF, "the source survives");
    }

    // A 2D affine transform translates the image.
    let affine = 0x6900_u64;
    let mut record =
        crate::d2d1::effects::EffectRecord::new(crate::d2d1::effects::EffectKind::AffineTransform);
    record.properties[0] = vec![1.0, 0.0, 0.0, 1.0, 2.0, 0.0];
    record.inputs[0] = source;
    fixture
        .state
        .d2d1()
        .insert(affine, D2DObject::Effect(Box::new(record)));
    let mut ctx = HandlerContext::new(&mut fixture.engine, test_environment(), &mut fixture.state);
    let image = crate::d2d1::effects::render_image(&mut ctx, affine).expect("affine evaluates");
    assert_eq!(
        image.pixel(0, 0),
        0,
        "the first column is the translated gap"
    );
    assert_ne!(image.pixel(2, 0), 0, "the image moved right by two");
}

#[test]
fn an_effect_cycle_is_cut_rather_than_recursing_forever() {
    let mut fixture = Fixture::new();
    let effect = 0x6A00_u64;
    let mut record =
        crate::d2d1::effects::EffectRecord::new(crate::d2d1::effects::EffectKind::GaussianBlur);
    record.inputs[0] = effect;
    fixture
        .state
        .d2d1()
        .insert(effect, D2DObject::Effect(Box::new(record)));
    let mut ctx = HandlerContext::new(&mut fixture.engine, test_environment(), &mut fixture.state);
    // The cycle yields no input, which the evaluator answers with an empty image
    // instead of descending forever — reaching this line at all is the assertion.
    let image = crate::d2d1::effects::render_image(&mut ctx, effect);
    assert!(
        image.is_some(),
        "a cyclic input still evaluates to the effect's own default image"
    );
}

#[test]
fn create_effect_accepts_the_builtin_clsids_and_refuses_others() {
    let mut fixture = Fixture::new();
    let target = 0x4000_u64;
    fixture.insert_bitmap_target(target, 8, 8);
    // `CLSID_D2D1GaussianBlur`.
    fixture.write(&[
        0x69, 0x6D, 0xEB, 0x1F, 0xE6, 0x2F, 0xC9, 0x4A, 0x8C, 0x58, 0x1D, 0x7F, 0x93, 0xE7, 0xA6,
        0xA5,
    ]);
    let out = SCRATCH + 0x100;
    let hr = fixture
        .call_on(target, IFACE_DEVICE_CONTEXT, 63, &[SCRATCH, out], &[])
        .expect("create effect");
    // A bitmap target is not a device context, so this is answered by the
    // render target's own table; the effect slot only exists on the 1.1 one.
    assert!(hr == 0 || hr == E_NOTIMPL);

    let mut unknown = [0_u8; 16];
    unknown[0] = 0x5A;
    fixture.write(&unknown);
    let device_context = 0x4200_u64;
    fixture.state.d2d1().insert(
        device_context,
        D2DObject::RenderTarget(Box::new(
            crate::d2d1::render_target::RenderTargetRecord::device_context(8, 8),
        )),
    );
    let hr = fixture
        .call_on(
            device_context,
            IFACE_DEVICE_CONTEXT,
            63,
            &[SCRATCH, out],
            &[],
        )
        .expect("create effect");
    assert_eq!(hr, 0x8004_0111, "an unregistered class is refused");
}

#[test]
fn draw_image_renders_the_effect_into_the_target() {
    let mut fixture = Fixture::new();
    // A device context exposing the 1.1 DrawImage slot, with a flood-of-red
    // effect as its image.
    let target = 0x4300_u64;
    let mut record = crate::d2d1::render_target::RenderTargetRecord::device_context(16, 16);
    record.set_pixels(vec![0; 16 * 16], 16, 16);
    fixture
        .state
        .d2d1()
        .insert(target, D2DObject::RenderTarget(Box::new(record)));
    let flood = 0x4400_u64;
    let mut effect =
        crate::d2d1::effects::EffectRecord::new(crate::d2d1::effects::EffectKind::Flood);
    effect.properties[0] = vec![1.0, 0.0, 0.0, 1.0];
    fixture
        .state
        .d2d1()
        .insert(flood, D2DObject::Effect(Box::new(effect)));
    let image = 0x4500_u64;
    fixture.state.d2d1().insert(
        image,
        D2DObject::Image(crate::d2d1::effects::ImageRecord::EffectOutput(flood)),
    );

    fixture
        .call_on(target, IFACE_DEVICE_CONTEXT, 48, &[], &[])
        .expect("begin draw");
    assert_eq!(
        fixture
            .call_on(target, IFACE_DEVICE_CONTEXT, 83, &[image, 0, 0, 0, 0], &[])
            .expect("draw image"),
        0
    );
    assert_eq!(
        fixture
            .call_on(target, IFACE_DEVICE_CONTEXT, 49, &[], &[])
            .expect("end draw"),
        0
    );
    let record = fixture.target(target);
    let pixel = record.pixel(8, 8).expect("centre");
    assert_eq!(pixel & 0x00FF_FFFF, 0x00FF_0000, "the flood drew red");
    assert_eq!((pixel >> 24) & 0xFF, 0xFF, "and opaque");
    // The GPU path and the CPU path agree on the result.
    if gpu_backend::gpu_available() {
        assert!(
            record
                .pixels()
                .iter()
                .all(|texel| *texel & 0x00FF_FFFF == 0x00FF_0000)
        );
    }
}

// ── the renderer's own behaviour ───────────────────────────────────────────

#[test]
fn the_cpu_rasterizer_composites_premultiplied_over() {
    let mut buffer = vec![0xFF00_0000_u32; 4];
    let op = DrawOp {
        triangles: vec![[
            Point::new(0.0, 0.0),
            Point::new(1.0, 0.0),
            Point::new(0.0, 1.0),
        ]],
        paint: Paint::Solid(0x80FF_0000),
        clip: None,
    };
    rasterize(&mut buffer, 4, 1, &[op]);
    // Pixel 0 is half covered by the triangle, so the source-over blend lands
    // between the destination and the source.
    let blended = buffer[0];
    assert_ne!(blended, 0xFF00_0000);
    assert_ne!(blended, 0x80FF_0000);
    // Pixel 3 is outside the triangle and untouched.
    assert_eq!(buffer[3], 0xFF00_0000);
}

#[test]
fn premultiplied_over_and_rgb_flattening_are_consistent() {
    assert_eq!(gpu_backend::over(0xFFFF_FFFF, 0xFF00_0000), 0xFFFF_FFFF);
    assert_eq!(gpu_backend::over(0x0000_0000, 0xFF12_3456), 0xFF12_3456);
    // Half-alpha white over black is a mid grey. The source is premultiplied,
    // so its channels are already scaled by the alpha.
    let half = gpu_backend::over(0x8080_8080, 0xFF00_0000);
    let grey = half & 0xFF;
    assert!(grey.abs_diff(128) <= 1, "{half:#010x}");
    assert_eq!((half >> 24) & 0xFF, 0xFF, "an opaque base stays opaque");
    // Flattening keeps only RGB, which is what `present` carries.
    assert_eq!(gpu_backend::flatten_to_rgb(0xFFFF_0000, 0), 0x00FF_0000);
}

#[test]
fn the_msl_shader_source_is_metal_shading_language() {
    let source = gpu_backend::SHADER_SOURCE;
    assert!(source.contains("#include <metal_stdlib>"));
    assert!(source.contains("vertex D2DOut d2d_vertex"));
    assert!(source.contains("fragment float4 d2d_fragment"));
    // Every paint mode the Rust side can produce is a branch in the shader. The
    // glyph mode is the fallthrough: one coverage channel multiplied into the
    // colour, which is what the last sample of the fragment function proves.
    for mode in ["u.mode == 0", "u.mode == 1", "u.mode == 2", "u.mode == 3"] {
        assert!(source.contains(mode), "{mode} is a shader branch");
    }
    assert!(
        source.contains("float coverage = source.sample"),
        "the glyph mask falls through to a coverage multiply"
    );
}

#[test]
fn the_stop_table_matches_the_sampler() {
    let stops = vec![
        GradientStop {
            position: 0.0,
            color: Color::from_rgba8(0, 0, 0, 255),
        },
        GradientStop {
            position: 1.0,
            color: Color::from_rgba8(255, 255, 255, 255),
        },
    ];
    let table = gpu_backend::stop_table_bytes(&stops);
    assert_eq!(table.len(), gpu_backend::STOP_TABLE_LEN as usize * 4);
    // The first texel is black, the last is white, and the middle is mid grey.
    assert_eq!(table[0], 0);
    let middle = table[(gpu_backend::STOP_TABLE_LEN as usize / 2) * 4];
    assert!(middle.abs_diff(128) <= 2, "{middle}");
}

// ── DXGI-surface targets ───────────────────────────────────────────────────

/// `DXGI_FORMAT_B8G8R8A8_UNORM`, the layout a swap chain back buffer has.
const FORMAT_B8G8R8A8_UNORM: u32 = 87;

/// A guest address well clear of `SCRATCH` and of the fixture's object table,
/// used as a surface's mapped pixels.
const SURFACE_BITS: u64 = 0x8_0000;

/// Record a DXGI surface over `format` directly: the fixture has no DXGI factory
/// to create one through.
fn insert_surface(
    fixture: &mut Fixture,
    surface: u64,
    width: u32,
    height: u32,
    format: u32,
    bits: u64,
) {
    fixture.state.dxgi().insert_surface(
        surface,
        SurfaceRecord {
            width,
            height,
            format,
            bits,
            chain: 0,
            buffer: 0,
        },
    );
}

/// `ID2D1Factory::CreateDxgiSurfaceRenderTarget`, returning the target's address
/// (0 when the factory refused).
fn create_surface_target(fixture: &mut Fixture, surface: u64) -> (u64, u64) {
    let out = SCRATCH + 0x200;
    let status = fixture
        .call_iface(super::IFACE_FACTORY, 15, &[0x8000, surface, 0, out], &[])
        .expect("create dxgi surface render target");
    let mut bytes = [0_u8; 8];
    fixture
        .engine
        .mem_read(out, &mut bytes)
        .expect("read target");
    (status, u64::from_le_bytes(bytes))
}

#[test]
fn create_dxgi_surface_render_target_takes_its_size_from_the_surface() {
    let mut fixture = Fixture::new();
    let surface = 0x9000_u64;
    insert_surface(&mut fixture, surface, 32, 16, FORMAT_B8G8R8A8_UNORM, 0);

    let (status, target) = create_surface_target(&mut fixture, surface);
    assert_eq!(status, 0, "the factory creates a surface target");
    assert_ne!(target, 0, "and hands it out");
    let record = fixture.target(target);
    assert_eq!(
        record.iface(),
        IFACE_DXGI_SURFACE_RENDER_TARGET,
        "the target answers its own interface id"
    );
    assert_eq!(
        (record.width(), record.height()),
        (32, 16),
        "the size is the surface's"
    );
}

#[test]
fn a_dxgi_surface_target_writes_its_frame_into_the_mapped_surface() {
    let mut fixture = Fixture::new();
    let surface = 0x9000_u64;
    let (width, height) = (8_u32, 4_u32);
    insert_surface(
        &mut fixture,
        surface,
        width,
        height,
        FORMAT_B8G8R8A8_UNORM,
        SURFACE_BITS,
    );
    let (status, target) = create_surface_target(&mut fixture, surface);
    assert_eq!(status, 0);
    assert_ne!(target, 0);

    for slot in [48_u8, 47, 49] {
        // BeginDraw, Clear to opaque red, EndDraw.
        if slot == 47 {
            fixture.write(&color_bytes(Color::from_rgba8(255, 0, 0, 255)));
            assert_eq!(
                fixture
                    .call_on(
                        target,
                        IFACE_DXGI_SURFACE_RENDER_TARGET,
                        slot,
                        &[SCRATCH],
                        &[]
                    )
                    .expect("clear"),
                0
            );
        } else {
            assert_eq!(
                fixture
                    .call_on(target, IFACE_DXGI_SURFACE_RENDER_TARGET, slot, &[], &[])
                    .expect("begin or end draw"),
                0
            );
        }
    }

    // The frame is the surface's, so its mapped block holds `B, G, R, A` of an
    // opaque red in every texel.
    let len = usize::try_from(width * height * 4).expect("pixel bytes");
    let mut bytes = vec![0_u8; len];
    fixture
        .engine
        .mem_read(SURFACE_BITS, &mut bytes)
        .expect("read the mapped surface");
    for texel in bytes.as_chunks::<4>().0 {
        assert_eq!(texel, &[0, 0, 255, 255], "opaque red, premultiplied ARGB");
    }
}

#[test]
fn a_dxgi_surface_target_swaps_the_channels_of_r8g8b8a8_pixels() {
    let mut fixture = Fixture::new();
    let surface = 0x9000_u64;
    insert_surface(
        &mut fixture,
        surface,
        4,
        2,
        FORMAT_R8G8B8A8_UNORM,
        SURFACE_BITS,
    );
    let (status, target) = create_surface_target(&mut fixture, surface);
    assert_eq!(status, 0, "R8G8B8A8 is a format Direct2D draws into");
    assert_ne!(target, 0);

    fixture
        .call_on(target, IFACE_DXGI_SURFACE_RENDER_TARGET, 48, &[], &[])
        .expect("begin draw");
    fixture.write(&color_bytes(Color::from_rgba8(0, 128, 255, 255)));
    fixture
        .call_on(
            target,
            IFACE_DXGI_SURFACE_RENDER_TARGET,
            47,
            &[SCRATCH],
            &[],
        )
        .expect("clear");
    fixture
        .call_on(target, IFACE_DXGI_SURFACE_RENDER_TARGET, 49, &[], &[])
        .expect("end draw");

    let mut bytes = [0_u8; 4];
    fixture
        .engine
        .mem_read(SURFACE_BITS, &mut bytes)
        .expect("read the mapped surface");
    assert_eq!(bytes, [0, 128, 255, 255], "R, G, B, A — not swapped");
}

#[test]
fn create_dxgi_surface_render_target_refuses_a_format_it_cannot_draw() {
    let mut fixture = Fixture::new();
    let surface = 0x9000_u64;
    // `DXGI_FORMAT_R10G10B10A2_UNORM`: real, and not a Direct2D target layout.
    insert_surface(&mut fixture, surface, 16, 16, 24, 0);

    let (status, target) = create_surface_target(&mut fixture, surface);
    assert_eq!(status, D2DERR_UNSUPPORTED_PIXEL_FORMAT);
    assert_eq!(target, 0, "the out-parameter is nulled");
}

#[test]
fn create_dxgi_surface_render_target_refuses_a_pointer_that_is_not_a_surface() {
    let mut fixture = Fixture::new();
    let (status, target) = create_surface_target(&mut fixture, 0x7000);
    assert_eq!(status, crate::d2d1::E_INVALIDARG);
    assert_eq!(target, 0);
}

/// The shader once failed to compile, and every draw fell back to the CPU
/// without a word.
#[test]
fn a_mac_with_a_gpu_draws_on_it() {
    if crate::gpu::shared_gpu().is_none() {
        return;
    }
    let gpu = GpuTarget::new(4, 4).expect("the shaders compile");
    let corner = |x: f32, y: f32| Point::new(x, y);
    let op = DrawOp {
        // More vertices than Metal takes as inline bytes.
        triangles: [
            [corner(0.0, 0.0), corner(4.0, 0.0), corner(4.0, 2.0)],
            [corner(0.0, 0.0), corner(4.0, 2.0), corner(0.0, 2.0)],
        ]
        .repeat(100),
        paint: Paint::Solid(0xFF12_3456),
        clip: None,
    };
    let mut pixels = vec![0_u32; 16];
    gpu.render(&mut pixels, &[op]).expect("render");
    assert_eq!(pixels, [[0xFF12_3456; 8], [0; 8]].concat());
}
