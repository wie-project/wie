//! `IDWriteTextAnalyzer`: which glyphs a text is drawn with, and where. Every
//! WPF program lays its text out through this.
//!
//! shortcut: one glyph a character and the font's own advances, so no
//! ligatures, kerning or joined scripts (Arabic, Indic); use a shaping crate
//! when those have to look right.

use ab_glyph::Font as _;
use anyhow::Result;

use super::{
    E_INVALIDARG, E_NOTIMPL, E_POINTER, S_OK, finish_object, handle_iunknown, read_f32_arg,
    read_u32_arg,
};
use crate::fake_va::HostComIface;
use crate::guest_call::{self, Arg, Check, Outcome, Step};
use crate::guest_memory::{read_bytes, read_u16, write_bytes, write_u32, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// `IID_IDWriteTextAnalyzer` = `{B7E6163E-7F46-43B4-84B3-E4E6249C365D}`.
pub(super) const IID_IDWRITE_TEXT_ANALYZER: [u8; 16] = [
    0x3E, 0x16, 0xE6, 0xB7, 0x46, 0x7F, 0xB4, 0x43, 0x84, 0xB3, 0xE4, 0xE6, 0x24, 0x9C, 0x36, 0x5D,
];

/// Three `IUnknown` slots and seven methods.
const TEXT_ANALYZER_SLOTS: usize = 10;
/// `IDWriteTextAnalysisSink::SetScriptAnalysis`.
const SET_SCRIPT_ANALYSIS: u64 = 3;
/// Scratch offsets: the sink, and the `DWRITE_SCRIPT_ANALYSIS` it is given.
const SINK: u64 = 0;
const SCRIPT: u64 = 8;
/// `E_NOT_SUFFICIENT_BUFFER`: the caller comes back with more room.
const E_NOT_SUFFICIENT_BUFFER: u64 = 0x8007_007A;
/// `DWRITE_SHAPING_GLYPH_PROPERTIES`: justify between characters, first glyph
/// of its cluster.
const CLUSTER_START: u16 = 0x12;
/// The same for a character with no width.
const ZERO_WIDTH: u16 = CLUSTER_START | 0x40;
/// The longest text shaped in one call; WPF sends lines.
const MAX_UNITS: u32 = 1 << 20;

/// `IDWriteFactory::CreateTextAnalyzer(analyzer)`.
pub(super) fn factory_create(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_object(
        ctx,
        1,
        HostComIface::DWriteTextAnalyzer,
        TEXT_ANALYZER_SLOTS,
        super::ObjectRecord::TextAnalyzer,
    )
}

/// `IDWriteTextAnalyzer`.
pub(super) fn dispatch(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    // The registers belong to the sink when `AnalyzeScript` is entered again.
    if slot == 3 {
        return analyze_script(ctx);
    }
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    match slot {
        // 5: AnalyzeNumberSubstitution(source, position, length, sink): digits
        // are drawn as they are written.
        5 => ctx.finish(S_OK),
        7 => get_glyphs(ctx),
        8 => get_placements(ctx, None),
        9 => {
            let pixels_per_dip = read_f32_arg(ctx, 10)?;
            get_placements(ctx, Some(pixels_per_dip))
        }
        // 4: AnalyzeBidi, 6: AnalyzeLineBreakpoints
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `AnalyzeScript(source, position, length, sink)`: the whole range as one run,
/// since every script is shaped alike.
fn analyze_script(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let frame = match guest_call::in_flight(ctx)? {
        Some(frame) => frame,
        None => {
            let position = read_u32_arg(ctx, 2)?;
            let length = read_u32_arg(ctx, 3)?;
            let sink = arg(&mut *ctx.engine, 4)?;
            if sink == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            if length == 0 {
                return ctx.finish(S_OK);
            }
            let frame = guest_call::open(ctx, [u64::from(position), u64::from(length), 0, 0])?;
            write_u64(&mut *ctx.engine, frame.scratch + SINK, sink)?;
            write_u64(&mut *ctx.engine, frame.scratch + SCRIPT, 0)?;
            frame
        }
    };
    let script = [Step::Call {
        object: SINK,
        slot: SET_SCRIPT_ANALYSIS,
        args: [
            Arg::Scratch(SINK),
            Arg::Value(frame.seeds[0]),
            Arg::Value(frame.seeds[1]),
            Arg::Value(frame.scratch + SCRIPT),
        ],
        check: Check::Hresult,
    }];
    match guest_call::drive(ctx, &script)? {
        Outcome::Pending(result) => Ok(result),
        Outcome::Done { failed } => ctx.finish(failed.unwrap_or(S_OK)),
    }
}

/// One character of the text and the index of its first UTF-16 unit.
#[derive(Debug, PartialEq, Eq)]
struct Character {
    start: usize,
    value: char,
}

/// The characters of `units`; a lone surrogate is U+FFFD.
fn characters(units: &[u16]) -> Vec<Character> {
    let mut start = 0;
    char::decode_utf16(units.iter().copied())
        .map(|decoded| {
            // Every lone surrogate becomes a character of one unit, too.
            let value = decoded.unwrap_or(char::REPLACEMENT_CHARACTER);
            let character = Character { start, value };
            start += value.len_utf16();
            character
        })
        .collect()
}

/// Whether a character takes no room: a control or a format character.
fn is_invisible(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{AD}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}')
}

/// The picture of a bracket in right-to-left text.
fn mirrored(ch: char) -> char {
    match ch {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        '«' => '»',
        '»' => '«',
        other => other,
    }
}

/// Read `count` UTF-16 units or glyph indices.
fn read_units(ctx: &mut HandlerContext<'_>, address: u64, count: u32) -> Result<Vec<u16>> {
    let mut bytes = vec![0_u8; usize::try_from(count)? * 2];
    read_bytes(&mut *ctx.engine, address, &mut bytes)?;
    Ok(bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect())
}

/// Write 16-bit values one after another.
fn write_units(ctx: &mut HandlerContext<'_>, address: u64, units: &[u16]) -> Result<()> {
    let bytes: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    write_bytes(&mut *ctx.engine, address, &bytes)
}

/// `GetGlyphs(text, length, face, sideways, rightToLeft, script, locale,
/// numberSubstitution, features, featureLengths, featureCount, maxGlyphs,
/// clusterMap, textProps, glyphs, glyphProps, actualGlyphs)`.
fn get_glyphs(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let text = arg(&mut *ctx.engine, 1)?;
    let length = read_u32_arg(ctx, 2)?;
    let face = arg(&mut *ctx.engine, 3)?;
    let right_to_left = read_u32_arg(ctx, 5)? != 0;
    let room = read_u32_arg(ctx, 12)?;
    let [cluster_map, text_props, glyphs, glyph_props, actual] = read_pointers(ctx, 13)?;
    if [text, cluster_map, text_props, glyphs, glyph_props, actual].contains(&0) {
        return ctx.finish(E_POINTER);
    }
    let font = ctx.state.dwrite().face(face).and_then(|face| face.font());
    let (Some(font), 1..=MAX_UNITS) = (font, length) else {
        return ctx.finish(E_INVALIDARG);
    };
    let units = read_units(ctx, text, length)?;
    let characters = characters(&units);
    let count = u32::try_from(characters.len())?;
    write_u32(&mut *ctx.engine, actual, count)?;
    if count > room {
        return ctx.finish(E_NOT_SUFFICIENT_BUFFER);
    }
    let mut map = vec![0_u16; units.len()];
    let mut indices = Vec::with_capacity(characters.len());
    let mut props = Vec::with_capacity(characters.len());
    for (glyph, character) in characters.iter().enumerate() {
        for unit in map.iter_mut().skip(character.start) {
            *unit = u16::try_from(glyph).unwrap_or(u16::MAX);
        }
        let invisible = is_invisible(character.value);
        let drawn = match character.value {
            _ if invisible => ' ',
            value if right_to_left => mirrored(value),
            value => value,
        };
        indices.push(font.glyph_id(drawn).0);
        props.push(if invisible { ZERO_WIDTH } else { CLUSTER_START });
    }
    write_units(ctx, cluster_map, &map)?;
    write_units(ctx, text_props, &vec![0; units.len()])?;
    write_units(ctx, glyphs, &indices)?;
    write_units(ctx, glyph_props, &props)?;
    ctx.finish(S_OK)
}

/// `N` pointer arguments from `first` on.
fn read_pointers<const N: usize>(ctx: &mut HandlerContext<'_>, first: usize) -> Result<[u64; N]> {
    let mut pointers = [0; N];
    for (index, pointer) in pointers.iter_mut().enumerate() {
        *pointer = arg(&mut *ctx.engine, first + index)?;
    }
    Ok(pointers)
}

/// `GetGlyphPlacements(text, clusterMap, textProps, length, glyphs, glyphProps,
/// glyphCount, face, emSize, …, advances, offsets)`. The GDI-compatible form has
/// three more arguments after the size, and whole pixels at `pixels_per_dip`.
fn get_placements(
    ctx: &mut HandlerContext<'_>,
    pixels_per_dip: Option<f32>,
) -> Result<WinApiHandlerResult> {
    let [glyphs, glyph_props] = read_pointers(ctx, 5)?;
    let count = read_u32_arg(ctx, 7)?;
    let face = arg(&mut *ctx.engine, 8)?;
    let em_size = read_f32_arg(ctx, 9)?;
    let last = if pixels_per_dip.is_some() { 20 } else { 17 };
    let [advances, offsets] = read_pointers(ctx, last)?;
    if glyphs == 0 || advances == 0 || offsets == 0 {
        return ctx.finish(E_POINTER);
    }
    let font = ctx.state.dwrite().face(face).and_then(|face| face.font());
    let (Some(font), 1..=MAX_UNITS) = (font, count) else {
        return ctx.finish(E_INVALIDARG);
    };
    let scale = em_size / font.units_per_em().unwrap_or(1000.0);
    let glyphs = read_units(ctx, glyphs, count)?;
    let mut out = Vec::with_capacity(glyphs.len() * 4);
    for (index, glyph) in (0_u64..).zip(glyphs) {
        let props = if glyph_props == 0 {
            CLUSTER_START
        } else {
            read_u16(&mut *ctx.engine, glyph_props + index * 2)?
        };
        let advance = if props == ZERO_WIDTH {
            0.0
        } else {
            font.h_advance_unscaled(ab_glyph::GlyphId(glyph)) * scale
        };
        let advance = match pixels_per_dip {
            Some(ratio) if ratio > 0.0 => (advance * ratio).round() / ratio,
            _ => advance,
        };
        out.extend(advance.to_le_bytes());
    }
    write_bytes(&mut *ctx.engine, advances, &out)?;
    write_bytes(&mut *ctx.engine, offsets, &vec![0; out.len() * 2])?;
    ctx.finish(S_OK)
}

#[cfg(test)]
mod tests {
    use super::{characters, is_invisible, mirrored};

    #[test]
    fn a_surrogate_pair_is_one_character_and_marks_take_no_room() {
        let units: Vec<u16> = "a\u{1F600}b".encode_utf16().collect();
        let found: Vec<_> = characters(&units)
            .iter()
            .map(|character| (character.start, character.value))
            .collect();
        assert_eq!(found, [(0, 'a'), (1, '\u{1F600}'), (3, 'b')]);
        // A lone surrogate still takes its one unit.
        assert_eq!(characters(&[0xD83D, 0x61])[1].start, 1);
        assert!(is_invisible('\u{200B}') && is_invisible('\n') && !is_invisible(' '));
        assert_eq!(mirrored('('), ')');
    }
}
