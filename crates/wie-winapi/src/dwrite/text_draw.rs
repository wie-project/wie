//! `IDWriteTextLayout::Draw`: the layout as glyph runs, handed one by one to
//! the guest's own `IDWriteTextRenderer`.
//!
//! This is also how a program that rasterizes its own text gets from characters
//! to positioned glyphs: gpui never looks at the metrics, only at the runs.

use ab_glyph::{Font as _, FontArc};
use anyhow::Result;
use wie_cpu::CpuEngine;

use super::fallback::fallback_family;
use super::font_file::alloc;
use super::font_set::{shared_face, system_face};
use super::{
    DEFAULT_FAMILY, E_INVALIDARG, E_OUTOFMEMORY, E_POINTER, FaceAxes, FontFaceRecord, LaidOut,
    NOTDEF_GLYPH, S_OK, TextFormatRecord, TextLayoutRecord, decode_next, font_scale, laid_out,
    read_f32_arg,
};
use crate::guest_call::{self, Arg, CallFrame, Check, Outcome, Step, Verdict};
use crate::guest_memory::{read_u64, write_bytes, write_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

/// `IDWriteTextRenderer::DrawGlyphRun`.
const DRAW_GLYPH_RUN: u64 = 6;

const TEXT_ALIGNMENT_TRAILING: u32 = 1;
const TEXT_ALIGNMENT_CENTER: u32 = 2;
const PARAGRAPH_ALIGNMENT_FAR: u32 = 1;
const PARAGRAPH_ALIGNMENT_CENTER: u32 = 2;

/// Scratch layout. `DrawGlyphRun(context, x, y, measuringMode, run,
/// description, effect)` takes its last four arguments from the first words.
const STACK_ARGUMENTS: [u64; 4] = [0x00, 0x08, 0x10, 0x18];
const RENDERER: u64 = 0x20;
const CONTEXT: u64 = 0x28;
/// The next entry of the run table.
const CURSOR: u64 = 0x30;
const ORIGIN_X: u64 = 0x38;
const ORIGIN_Y: u64 = 0x40;

/// A run table entry: run, description, x, y. A zero run ends the table.
const ENTRY_SIZE: u64 = 32;

/// One `DrawGlyphRun` call.
#[derive(Debug)]
struct GlyphRun {
    face: FontFaceRecord,
    font_size: f32,
    x: f32,
    baseline: f32,
    /// First UTF-16 unit of the run.
    start: usize,
    glyphs: Vec<u16>,
    advances: Vec<f32>,
    /// The glyph each UTF-16 unit starts at.
    clusters: Vec<u16>,
}

/// One font a layout draws with.
struct RunFont {
    face: FontFaceRecord,
    font: FontArc,
    /// The size over the design units per em.
    per_unit: f32,
    font_size: f32,
}

impl RunFont {
    fn new(face: FontFaceRecord, font_size: f32) -> Option<Self> {
        let font = face.font()?;
        Some(Self {
            face,
            per_unit: font_scale(&font, font_size).per_unit,
            font,
            font_size,
        })
    }

    fn of(format: &TextFormatRecord) -> Option<Self> {
        let face = format.face();
        let face = if face.custom.is_some() {
            face
        } else {
            system_face(&face.family, face.axes)
                .or_else(|| system_face(DEFAULT_FAMILY, face.axes))?
        };
        Self::new(face, format.font_size)
    }
}

/// Whether a character never draws and never leaves the font of its run.
fn is_invisible(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{200B}'..='\u{200F}' | '\u{2060}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}')
}

/// Split a layout into runs of one font on one line.
///
/// shortcut: one glyph per character, left to right, with no ligature, kerning
/// or reordering; Arabic and Indic text needs a shaper here.
fn glyph_runs(layout: &TextLayoutRecord, laid: &LaidOut) -> Vec<GlyphRun> {
    let mut fonts: Vec<RunFont> = Vec::new();
    let mut style_font = None;
    let mut runs = Vec::new();
    let format = &layout.format;
    let slack = |limit: f32, used: f32| {
        if limit.is_finite() {
            (limit - used).max(0.0)
        } else {
            0.0
        }
    };
    let below = slack(layout.max_height, laid.height());
    let top = match format.paragraph_alignment {
        PARAGRAPH_ALIGNMENT_FAR => below,
        PARAGRAPH_ALIGNMENT_CENTER => below / 2.0,
        _ => 0.0,
    };
    for (line_index, line) in laid.lines.iter().enumerate() {
        let beside = slack(layout.max_width, line.width);
        let mut pen = match format.text_alignment {
            TEXT_ALIGNMENT_TRAILING => beside,
            TEXT_ALIGNMENT_CENTER => beside / 2.0,
            _ => 0.0,
        };
        let baseline = top + line_index as f32 * laid.line_height + laid.ascent;
        let mut open: Option<(usize, GlyphRun)> = None;
        let mut unit = line.start;
        while unit < line.end.saturating_sub(line.newline)
            && let Some((ch, len)) = decode_next(&layout.units, unit)
        {
            let style: *const TextFormatRecord = layout.style_at(unit);
            let base = match style_font {
                Some((known, font)) if std::ptr::eq(known, style) => font,
                _ => {
                    let Some(font) = RunFont::of(layout.style_at(unit)) else {
                        return Vec::new();
                    };
                    fonts.push(font);
                    let index = fonts.len() - 1;
                    style_font = Some((style, index));
                    index
                }
            };
            let (index, glyph, advance) = if is_invisible(ch) {
                let index = open.as_ref().map_or(base, |(index, _)| *index);
                (index, fonts[index].font.glyph_id(' ').0, 0.0)
            } else {
                let index = font_with(&mut fonts, base, layout.style_at(unit), ch);
                let font = &fonts[index];
                let glyph = font.font.glyph_id(ch);
                let advance = font.font.h_advance_unscaled(glyph) * font.per_unit;
                (index, glyph.0, advance)
            };
            let continues = open.as_ref().is_some_and(|(font, run)| {
                *font == index && run.clusters.len() < usize::from(u16::MAX) - 1
            });
            if !continues {
                runs.extend(open.take().map(|(_, run)| run));
            }
            let (_, run) = open.get_or_insert_with(|| {
                let font = &fonts[index];
                let run = GlyphRun {
                    face: font.face.clone(),
                    font_size: font.font_size,
                    x: pen,
                    baseline,
                    start: unit,
                    glyphs: Vec::new(),
                    advances: Vec::new(),
                    clusters: Vec::new(),
                };
                (index, run)
            });
            let cluster = u16::try_from(run.glyphs.len()).unwrap_or(u16::MAX);
            run.clusters.extend(std::iter::repeat_n(cluster, len));
            run.glyphs.push(glyph);
            run.advances.push(advance);
            pen += advance;
            unit = unit.saturating_add(len);
        }
        runs.extend(open.map(|(_, run)| run));
    }
    runs
}

/// The index in `fonts` of the font that draws `ch`: the style's own, or the
/// substitute its fallback names.
fn font_with(fonts: &mut Vec<RunFont>, base: usize, format: &TextFormatRecord, ch: char) -> usize {
    if fonts[base].font.glyph_id(ch).0 != NOTDEF_GLYPH {
        return base;
    }
    let axes: FaceAxes = fonts[base].face.axes;
    let Some(face) =
        fallback_family(&format.fallback, axes, ch).and_then(|family| system_face(&family, axes))
    else {
        return base;
    };
    let known = fonts.iter().position(|font| {
        font.font_size == format.font_size
            && font.face.custom.is_none()
            && font.face.family == face.family
            && font.face.axes == face.axes
    });
    known.unwrap_or_else(|| match RunFont::new(face, format.font_size) {
        Some(font) => {
            fonts.push(font);
            fonts.len() - 1
        }
        None => base,
    })
}

/// A block of guest memory put together before its address is known.
#[derive(Default)]
struct Block {
    bytes: Vec<u8>,
    /// Where `bytes` holds an offset that must become an address.
    pointers: Vec<usize>,
}

impl Block {
    fn align(&mut self) {
        self.bytes.resize(self.bytes.len().next_multiple_of(8), 0);
    }

    fn here(&self) -> u64 {
        u64::try_from(self.bytes.len()).unwrap_or(0)
    }

    /// Append an array, answering its offset.
    fn data(&mut self, bytes: impl IntoIterator<Item = u8>) -> u64 {
        self.align();
        let at = self.here();
        self.bytes.extend(bytes);
        at
    }

    fn u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn pointer(&mut self, offset: u64) {
        self.pointers.push(self.bytes.len());
        self.u64(offset);
    }

    /// Copy the block into the guest; `(address, address)` of 0 when its heap
    /// is exhausted.
    fn place(mut self, ctx: &mut HandlerContext<'_>) -> Result<u64> {
        let address = alloc(ctx, self.here().max(1));
        if address == 0 {
            return Ok(0);
        }
        for at in self.pointers {
            if let Some(word) = self.bytes.get_mut(at..at + 8)
                && let Ok(offset) = <[u8; 8]>::try_from(&*word)
            {
                word.copy_from_slice(&(address + u64::from_le_bytes(offset)).to_le_bytes());
            }
        }
        write_bytes(&mut *ctx.engine, address, &self.bytes)?;
        Ok(address)
    }
}

/// The guest structures of `runs`, and the offset of the table naming them.
/// `None` when the guest heap has no room for a font face.
fn build_block(
    ctx: &mut HandlerContext<'_>,
    layout: &TextLayoutRecord,
    runs: &[GlyphRun],
    origin: (f32, f32),
) -> Result<Option<(Block, u64)>> {
    let mut block = Block::default();
    let wide = |units: &[u16]| -> Vec<u8> {
        let ended = units.iter().chain(std::iter::once(&0));
        ended.flat_map(|unit| unit.to_le_bytes()).collect()
    };
    let text = block.data(wide(&layout.units));
    let locale: Vec<u16> = layout.format.locale.encode_utf16().collect();
    let locale = block.data(wide(&locale));
    let mut table = Vec::new();
    for run in runs {
        let face = shared_face(ctx, &run.face)?;
        if face == 0 {
            return Ok(None);
        }
        // The table keeps the face alive; the run only borrows it.
        ctx.state.dwrite().release(face);
        let count = u32::try_from(run.glyphs.len()).unwrap_or(0);
        let glyphs = block.data(run.glyphs.iter().flat_map(|glyph| glyph.to_le_bytes()));
        let advances = block.data(run.advances.iter().flat_map(|value| value.to_le_bytes()));
        let offsets = block.data(std::iter::repeat_n(0, run.glyphs.len() * 8));
        let clusters = block.data(run.clusters.iter().flat_map(|index| index.to_le_bytes()));
        block.align();
        // DWRITE_GLYPH_RUN
        let glyph_run = block.here();
        block.u64(face);
        block.u32(run.font_size.to_bits());
        block.u32(count);
        block.pointer(glyphs);
        block.pointer(advances);
        block.pointer(offsets);
        block.u32(0); // isSideways
        block.u32(0); // bidiLevel
        // DWRITE_GLYPH_RUN_DESCRIPTION
        let description = block.here();
        block.pointer(locale);
        block.pointer(text + u64::try_from(run.start).unwrap_or(0) * 2);
        block.u32(u32::try_from(run.clusters.len()).unwrap_or(0));
        block.u32(0);
        block.pointer(clusters);
        block.u32(u32::try_from(run.start).unwrap_or(0));
        block.u32(0);
        table.push((glyph_run, description, run));
    }
    let entries = block.here();
    for (glyph_run, description, run) in table {
        block.pointer(glyph_run);
        block.pointer(description);
        block.u64(u64::from((origin.0 + run.x).to_bits()));
        block.u64(u64::from((origin.1 + run.baseline).to_bits()));
    }
    block.u64(0);
    Ok(Some((block, entries)))
}

/// `IDWriteTextLayout::Draw(clientDrawingContext, renderer, originX, originY)`.
///
/// shortcut: underlines and strikethroughs are not reported, and the renderer
/// is not asked about pixel snapping; add them for a guest that draws text with
/// either.
pub(super) fn layout_draw(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let frame = match guest_call::in_flight(ctx)? {
        Some(frame) => frame,
        None => {
            let this = ctx.engine.read_rcx()?;
            let context = arg(&mut *ctx.engine, 1)?;
            let renderer = arg(&mut *ctx.engine, 2)?;
            let origin = (read_f32_arg(ctx, 3)?, read_f32_arg(ctx, 4)?);
            if renderer == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(laid) = laid_out(ctx, this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let Some(layout) = ctx.state.dwrite().layout(this).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            let runs = glyph_runs(&layout, &laid);
            if runs.is_empty() {
                return ctx.finish(S_OK);
            }
            let Some((block, entries)) = build_block(ctx, &layout, &runs, origin)? else {
                return ctx.finish(E_OUTOFMEMORY);
            };
            let block = block.place(ctx)?;
            if block == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            let frame = guest_call::open(ctx, [block, 0, 0, 0])?;
            for (offset, value) in [
                (RENDERER, renderer),
                (CONTEXT, context),
                (CURSOR, block + entries),
            ] {
                write_u64(&mut *ctx.engine, frame.scratch + offset, value)?;
            }
            frame
        }
    };
    let script = [
        Step::Host(next_run),
        Step::Call {
            object: RENDERER,
            slot: DRAW_GLYPH_RUN,
            args: [
                Arg::Scratch(RENDERER),
                Arg::Scratch(CONTEXT),
                Arg::Float(ORIGIN_X),
                Arg::Float(ORIGIN_Y),
            ],
            check: Check::Hresult,
        },
        Step::Host(|_, _, _| Ok(Verdict::Jump(0))),
    ];
    let failed = match guest_call::drive(ctx, &script)? {
        Outcome::Pending(result) => return Ok(result),
        Outcome::Done { failed } => failed,
    };
    let _freed = ctx
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .free_coherent(ctx.engine, frame.seeds[0]);
    ctx.finish(failed.unwrap_or(S_OK))
}

/// Load the next table entry into the argument words, or end the script. The
/// callee owns its stack arguments, so they are written afresh for every call.
fn next_run(
    engine: &mut dyn CpuEngine,
    _state: &mut WinApiState,
    frame: &CallFrame,
) -> Result<Verdict> {
    let entry = read_u64(engine, frame.scratch + CURSOR)?;
    let run = read_u64(engine, entry)?;
    if run == 0 {
        return Ok(Verdict::Jump(3));
    }
    let [mode, run_argument, description, effect] = STACK_ARGUMENTS;
    let words = [
        (mode, 0),
        (run_argument, run),
        (description, read_u64(engine, entry + 8)?),
        (effect, 0),
        (ORIGIN_X, read_u64(engine, entry + 16)?),
        (ORIGIN_Y, read_u64(engine, entry + 24)?),
        (CURSOR, entry + ENTRY_SIZE),
    ];
    for (offset, value) in words {
        write_u64(engine, frame.scratch + offset, value)?;
    }
    Ok(Verdict::Continue)
}

#[cfg(test)]
mod tests {
    use super::super::{StyleSpan, TextFormatRecord, TextLayoutRecord, measure};
    use std::sync::Arc;

    use super::glyph_runs;

    /// A run ends where the font does, positions carry on from one run to the
    /// next, and a surrogate pair is one cluster of two units.
    #[test]
    fn a_layout_splits_into_runs_of_one_font() {
        let mut layout = TextLayoutRecord {
            format: TextFormatRecord {
                family: "Menlo".to_owned(),
                fallback: Arc::default(),
                ..TextFormatRecord::default()
            },
            units: "ab\u{65E5}c\u{1D400}".encode_utf16().collect(),
            ..TextLayoutRecord::default()
        };
        layout.restyle(1, 1, |format| format.font_size = 24.0);
        assert_eq!(
            layout
                .spans
                .iter()
                .map(|span: &StyleSpan| span.end)
                .collect::<Vec<_>>(),
            [1, 2, 6]
        );
        let laid = measure(&layout.units, &layout.format, &layout.spans, f32::INFINITY);
        let runs = glyph_runs(&layout, &laid);
        if runs.is_empty() {
            return; // No fonts on this host.
        }
        let starts: Vec<usize> = runs.iter().map(|run| run.start).collect();
        assert_eq!(starts[..4], [0, 1, 2, 3], "{runs:?}");
        assert_eq!(runs[1].font_size, 24.0);
        assert_ne!(runs[2].face.family, "Menlo");
        assert_eq!(runs[3].face.family, "Menlo");
        for pair in runs.windows(2) {
            let end = pair[0].x + pair[0].advances.iter().sum::<f32>();
            assert!((pair[1].x - end).abs() < 0.01);
        }
        let last = runs.last().expect("a run");
        assert_eq!(last.clusters.last(), last.clusters.iter().rev().nth(1));
        let units: usize = runs.iter().map(|run| run.clusters.len()).sum();
        assert_eq!(units, layout.units.len());
    }
}
