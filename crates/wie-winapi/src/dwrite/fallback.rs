//! `IDWriteFontFallback` — which installed font draws a character.
//!
//! The text to map lives behind the guest's own `IDWriteTextAnalysisSource`,
//! so `MapCharacters` calls `GetTextAtPosition` back through [`guest_call`]
//! before it can answer.

use anyhow::Result;

use super::{
    E_INVALIDARG, E_NOTIMPL, E_POINTER, FONT_SLOTS, FaceAxes, FontFaceRecord, ObjectRecord, S_OK,
    canonical_family, decode_next, finish_object, font_db, handle_iunknown, read_u32_arg,
    read_utf16_arg, resolve_face, system_family_list,
};
use crate::fake_va::HostComIface;
use crate::guest_call::{self, Arg, Check, Outcome, Step};
use crate::guest_memory::{read_bytes, read_u32, read_u64, write_u32, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};
use ab_glyph::Font as _;

/// `IID_IDWriteFontFallback` = `{EFA008F9-F7A1-48BF-B05C-F224713CC0FF}`.
pub(super) const IID_IDWRITE_FONT_FALLBACK: [u8; 16] = [
    0xF9, 0x08, 0xA0, 0xEF, 0xA1, 0xF7, 0xBF, 0x48, 0xB0, 0x5C, 0xF2, 0x24, 0x71, 0x3C, 0xC0, 0xFF,
];

pub(super) const FONT_FALLBACK_SLOTS: usize = 4;

/// `IDWriteTextAnalysisSource::GetTextAtPosition`.
const GET_TEXT_AT_POSITION: u64 = 3;

/// Scratch layout of the one guest call.
const SOURCE: u64 = 0x00;
const TEXT: u64 = 0x08;
const TEXT_LENGTH: u64 = 0x10;

/// The most UTF-16 units one call maps; the caller loops over the rest.
const MAX_MAPPED_UNITS: u32 = 1024;

/// macOS families tried before the rest of the collection, so a symbol does not
/// land in whichever decorative font sorts first.
const PREFERRED: [&str; 13] = [
    "Helvetica Neue",
    "Menlo",
    "Apple Symbols",
    "Hiragino Sans",
    "PingFang SC",
    "Apple SD Gothic Neo",
    "Geeza Pro",
    "Arial Hebrew",
    "Thonburi",
    "Kohinoor Devanagari",
    "Apple Color Emoji",
    "STIX Two Math",
    "Arial Unicode MS",
];

/// Whether `family` has a glyph for `ch`.
fn covers(family: &str, axes: FaceAxes, ch: char) -> bool {
    canonical_family(font_db(), family).is_some()
        && resolve_face(family, axes).is_some_and(|id| {
            font_db()
                .with_face_data(id, |data, index| {
                    ab_glyph::FontRef::try_from_slice_and_index(data, index)
                        .is_ok_and(|font| font.glyph_id(ch).0 != super::NOTDEF_GLYPH)
                })
                .unwrap_or(false)
        })
}

/// The family that draws `ch`: the caller's own first, then [`PREFERRED`],
/// then anything installed.
fn family_for(base: &str, axes: FaceAxes, ch: char) -> Option<String> {
    if covers(base, axes, ch) {
        return Some(base.to_owned());
    }
    PREFERRED
        .iter()
        .copied()
        .find(|family| covers(family, axes, ch))
        .map(str::to_owned)
        .or_else(|| {
            // Dot-prefixed families are macOS-private UI fonts.
            system_family_list()
                .iter()
                .find(|family| !family.starts_with('.') && covers(family, axes, ch))
                .cloned()
        })
}

/// The family for the head of `units` and how many units it covers.
///
/// A head no font covers maps to `None`, for exactly that one character.
fn map_run(units: &[u16], base: &str, axes: FaceAxes) -> (Option<String>, usize) {
    let Some((first, mut mapped)) = decode_next(units, 0) else {
        return (None, units.len().min(1));
    };
    let Some(family) = family_for(base, axes, first) else {
        return (None, mapped);
    };
    while let Some((ch, len)) = decode_next(units, mapped) {
        // Joiners and variation selectors stay with the run they modify.
        let joins = matches!(ch, '\u{200C}' | '\u{200D}' | '\u{FE00}'..='\u{FE0F}');
        if !joins && !covers(&family, axes, ch) {
            break;
        }
        mapped += len;
    }
    (Some(family), mapped)
}

/// `IDWriteFontFallback`.
pub(super) fn dispatch_font_fallback(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    // Ahead of every register read: on a re-entry they belong to the callee.
    if slot == 3 {
        return map_characters(ctx);
    }
    let this = ctx.engine.read_rcx()?;
    match handle_iunknown(ctx, this, slot)? {
        Some(result) => Ok(result),
        None => ctx.finish(E_NOTIMPL),
    }
}

/// `MapCharacters(source, position, length, baseCollection, baseFamily, weight,
/// style, stretch, mappedLength, mappedFont, scale)`.
fn map_characters(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let frame = match guest_call::in_flight(ctx)? {
        Some(frame) => frame,
        None => {
            let source = arg(&mut *ctx.engine, 1)?;
            let position = read_u32_arg(ctx, 2)?;
            let length = read_u32_arg(ctx, 3)?;
            let mapped_length = arg(&mut *ctx.engine, 9)?;
            let mapped_font = arg(&mut *ctx.engine, 10)?;
            if source == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            if mapped_length == 0 || mapped_font == 0 {
                return ctx.finish(E_POINTER);
            }
            let frame = guest_call::open(ctx, [u64::from(position), u64::from(length), 0, 0])?;
            write_u64(&mut *ctx.engine, frame.scratch + SOURCE, source)?;
            write_u64(&mut *ctx.engine, frame.scratch + TEXT, 0)?;
            write_u64(&mut *ctx.engine, frame.scratch + TEXT_LENGTH, 0)?;
            frame
        }
    };
    let script = [Step::Call {
        object: SOURCE,
        slot: GET_TEXT_AT_POSITION,
        args: [
            Arg::Scratch(SOURCE),
            Arg::Value(frame.seeds[0]),
            Arg::Value(frame.scratch + TEXT),
            Arg::Value(frame.scratch + TEXT_LENGTH),
        ],
        check: Check::Hresult,
    }];
    if let Some(code) = match guest_call::drive(ctx, &script)? {
        Outcome::Pending(result) => return Ok(result),
        Outcome::Done { failed } => failed,
    } {
        return ctx.finish(code);
    }

    // The frame is collapsed, so the caller's stack arguments are back in reach.
    let text = read_u64(&mut *ctx.engine, frame.scratch + TEXT)?;
    let available = read_u32(&mut *ctx.engine, frame.scratch + TEXT_LENGTH)?;
    let requested = u32::try_from(frame.seeds[1]).unwrap_or(u32::MAX);
    let length = available.min(requested).min(MAX_MAPPED_UNITS);
    let mut units = Vec::new();
    if text != 0 && length != 0 {
        let mut bytes = vec![0_u8; usize::try_from(length).unwrap_or(0) * 2];
        read_bytes(&mut *ctx.engine, text, &mut bytes)?;
        units.extend(
            bytes
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]])),
        );
    }
    let base_ptr = arg(&mut *ctx.engine, 5)?;
    let base = read_utf16_arg(ctx, base_ptr, u32::MAX)?;
    let axes = FaceAxes {
        weight: read_u32_arg(ctx, 6)?,
        style: read_u32_arg(ctx, 7)?,
        stretch: read_u32_arg(ctx, 8)?,
    };
    let mapped_length = arg(&mut *ctx.engine, 9)?;
    let mapped_font = arg(&mut *ctx.engine, 10)?;
    let scale = arg(&mut *ctx.engine, 11)?;

    let (family, mapped) = map_run(&units, &base, axes);
    write_u32(
        &mut *ctx.engine,
        mapped_length,
        u32::try_from(mapped).unwrap_or(0),
    )?;
    if scale != 0 {
        write_u32(&mut *ctx.engine, scale, 1.0_f32.to_bits())?;
    }
    let Some(family) = family else {
        // Not an error: "no font has it" is a NULL font and a skip length.
        write_u64(&mut *ctx.engine, mapped_font, 0)?;
        return ctx.finish(S_OK);
    };
    finish_object(
        ctx,
        10,
        HostComIface::DWriteFont,
        FONT_SLOTS,
        ObjectRecord::Font(FontFaceRecord {
            family,
            axes,
            custom: None,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::{FaceAxes, map_run};

    /// The run stops where the font's coverage does, surrogate pairs count as
    /// two units, and a character nothing covers is skipped alone.
    #[test]
    fn a_run_ends_at_the_first_character_its_font_lacks() {
        let axes = FaceAxes::default();
        let units: Vec<u16> = "abc\u{65E5}".encode_utf16().collect();
        let (family, mapped) = map_run(&units, "Menlo", axes);
        assert_eq!(family.as_deref(), Some("Menlo"));
        assert_eq!(mapped, 3);

        let (family, mapped) = map_run(&units[3..], "Menlo", axes);
        assert!(family.is_some_and(|family| family != "Menlo"));
        assert_eq!(mapped, 1);

        let unassigned: Vec<u16> = "\u{E0FFF}a".encode_utf16().collect();
        assert_eq!(map_run(&unassigned, "Menlo", axes), (None, 2));
    }
}
