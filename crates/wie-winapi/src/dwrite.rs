//! Handles `DWRITE.dll` — DirectWrite text layout, font enumeration and glyph
//! measurement.
//!
//! Pure Rust (zero `unsafe`): font identity comes from `fontdb`'s system-font
//! scan and every metric and advance comes from `ab_glyph`'s tables, so a guest
//! that measures text here and draws it through its own rasterizer measures and
//! draws the same font. Eighteen COM interfaces are implemented — factory (up
//! to `IDWriteFactory6`), GDI interop, font collection (up to
//! `IDWriteFontCollection2`), font list, family, font, font face (up to
//! `IDWriteFontFace5`), text format, text layout, typography, rendering
//! params, glyph-run analysis, localized strings, font fallback
//! ([`fallback`]) and font files ([`font_file`]) — over the
//! `DWriteCreateFactory` export.
//!
//! ## What is real, and what is honest
//!
//! Layout is a single-font-size, left-to-right, top-to-bottom line breaker:
//! hard breaks come from `\r\n`/`\r`/`\n`, soft breaks from the last space or
//! tab that fits `SetMaxWidth`, and an unbreakable overlong line breaks at the
//! overflowing character ("emergency break"), which is what DirectWrite's own
//! `DWRITE_WORD_WRAPPING_WRAP` does. `GetMetrics`, `GetLineMetrics` and the two
//! hit tests all read that same measurement, so they cannot disagree with each
//! other or with the advances a guest computes for itself.
//!
//! What DirectWrite does through tables `ab_glyph` does not expose is stated
//! rather than guessed: underline and strikethrough positions are derived from
//! the em square (`POST` table metrics are not in `ab_glyph`'s surface) and
//! marked as such at [`font_metrics_for`]. Glyph-run analysis rasterizes for
//! real: `CreateGlyphRunAnalysis` composes every glyph of the run into one
//! coverage buffer (see [`analyze_glyph_run`]) that `CreateAlphaTexture` hands
//! the guest, and `TryGetFontTable` serves the font file's own sfnt table
//! bytes. `GetGlyphRunOutline` traces each glyph with `ab_glyph`'s outlines
//! and calls the guest's geometry sink back through a [`guest_call`] script
//! (see [`font_face_get_glyph_run_outline`]). Fonts the guest
//! supplies the bytes of are [`custom_font`]'s, and shaping for a guest that
//! lays text out itself is [`text_analyzer`]'s. What is still missing —
//! `HitTestTextRange` — answers `E_NOTIMPL` with its
//! out-parameters nulled, so a caller sees "unsupported" and not a plausible
//! lie.

mod custom_font;
mod fallback;
mod font_file;
mod font_set;
mod text_analyzer;
mod text_draw;

use std::sync::{Arc, Mutex, OnceLock, Weak};

use ab_glyph::{Font, FontArc, ScaleFont as _};
use anyhow::{Context as _, Result};
use foldhash::{HashMap, HashSet};
use fontdb::{Family, Query, Stretch, Style, Weight};

use crate::fake_va::HostComIface;
use crate::guest_call::{self, Arg, Check, Outcome, Step};
use crate::guest_memory::{read_bytes, write_bytes, write_u32, write_u64};
use crate::guest_string::{read_utf16_lossy, write_utf16_c_string};
use crate::host_com::{IID_IUNKNOWN, alloc_host_com_object, parse_com_slot};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const S_OK: u64 = 0;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const E_INVALIDARG: u64 = 0x8007_0057;
const E_FAIL: u64 = 0x8000_4005;
/// `DWRITE_E_NOCOLOR`: the run has no color layers, draw it as plain glyphs.
const DWRITE_E_NOCOLOR: u64 = 0x8898_500C;

// ── interface ids ──────────────────────────────────────────────────────────

/// `IID_IDWriteFactory` = `{B859EE5A-D838-4B5B-A2E8-1ADC7D93DB48}`.
const IID_IDWRITE_FACTORY: [u8; 16] = [
    0x5A, 0xEE, 0x59, 0xB8, 0x38, 0xD8, 0x5B, 0x4B, 0xA2, 0xE8, 0x1A, 0xDC, 0x7D, 0x93, 0xDB, 0x48,
];

/// `IID_IDWriteFontCollection` = `{A84CEE02-3EEA-4EEE-A827-87C1A02A0FCC}`.
const IID_IDWRITE_FONT_COLLECTION: [u8; 16] = [
    0x02, 0xEE, 0x4C, 0xA8, 0xEA, 0x3E, 0xEE, 0x4E, 0xA8, 0x27, 0x87, 0xC1, 0xA0, 0x2A, 0x0F, 0xCC,
];

/// `IID_IDWriteFontFamily` = `{DA20D8EF-812A-4C43-9802-62EC4ABD7ADD}`.
const IID_IDWRITE_FONT_FAMILY: [u8; 16] = [
    0xEF, 0xD8, 0x20, 0xDA, 0x2A, 0x81, 0x43, 0x4C, 0x98, 0x02, 0x62, 0xEC, 0x4A, 0xBD, 0x7A, 0xDD,
];

/// `IID_IDWriteFont` = `{ACD16696-8C14-4F5D-877E-FE3FC1D32737}`.
const IID_IDWRITE_FONT: [u8; 16] = [
    0x96, 0x66, 0xD1, 0xAC, 0x14, 0x8C, 0x5D, 0x4F, 0x87, 0x7E, 0xFE, 0x3F, 0xC1, 0xD3, 0x27, 0x37,
];

/// `IID_IDWriteFontFace` = `{5F49804D-7024-4D43-BFA9-D25984F53849}`.
const IID_IDWRITE_FONT_FACE: [u8; 16] = [
    0x4D, 0x80, 0x49, 0x5F, 0x24, 0x70, 0x43, 0x4D, 0xBF, 0xA9, 0xD2, 0x59, 0x84, 0xF5, 0x38, 0x49,
];

/// `IID_IDWriteTextFormat` = `{9C906818-31D7-4FD3-A151-7C5E225DB55A}`.
const IID_IDWRITE_TEXT_FORMAT: [u8; 16] = [
    0x18, 0x68, 0x90, 0x9C, 0xD7, 0x31, 0xD3, 0x4F, 0xA1, 0x51, 0x7C, 0x5E, 0x22, 0x5D, 0xB5, 0x5A,
];

/// `IID_IDWriteTextFormat1` = `{5F174B49-0D8B-4CFB-8BCA-F1CCE9D06C67}`.
const IID_IDWRITE_TEXT_FORMAT1: [u8; 16] = [
    0x49, 0x4B, 0x17, 0x5F, 0x8B, 0x0D, 0xFB, 0x4C, 0x8B, 0xCA, 0xF1, 0xCC, 0xE9, 0xD0, 0x6C, 0x67,
];

/// `IID_IDWriteTextLayout` = `{53737037-6D14-410B-9BFE-0B182BB70961}`.
const IID_IDWRITE_TEXT_LAYOUT: [u8; 16] = [
    0x37, 0x70, 0x73, 0x53, 0x14, 0x6D, 0x0B, 0x41, 0x9B, 0xFE, 0x0B, 0x18, 0x2B, 0xB7, 0x09, 0x61,
];

/// `IID_IDWriteTypography` = `{55F1112B-1DC2-4B3C-9541-F46894ED85B6}`.
const IID_IDWRITE_TYPOGRAPHY: [u8; 16] = [
    0x2B, 0x11, 0xF1, 0x55, 0xC2, 0x1D, 0x3C, 0x4B, 0x95, 0x41, 0xF4, 0x68, 0x94, 0xED, 0x85, 0xB6,
];

/// `IID_IDWriteRenderingParams` = `{2F0DA53A-2ADD-47CD-82EE-D9EC34688E75}`.
const IID_IDWRITE_RENDERING_PARAMS: [u8; 16] = [
    0x3A, 0xA5, 0x0D, 0x2F, 0xDD, 0x2A, 0xCD, 0x47, 0x82, 0xEE, 0xD9, 0xEC, 0x34, 0x68, 0x8E, 0x75,
];

/// `IID_IDWriteRenderingParams1` = `{94413CF4-A6FC-4248-8B50-6674348FCAD3}`.
const IID_IDWRITE_RENDERING_PARAMS1: [u8; 16] = [
    0xF4, 0x3C, 0x41, 0x94, 0xFC, 0xA6, 0x48, 0x42, 0x8B, 0x50, 0x66, 0x74, 0x34, 0x8F, 0xCA, 0xD3,
];

/// `IID_IDWriteRenderingParams2` = `{F9D711C3-9777-40AE-87E8-3E5AF9BF0948}`.
const IID_IDWRITE_RENDERING_PARAMS2: [u8; 16] = [
    0xC3, 0x11, 0xD7, 0xF9, 0x77, 0x97, 0xAE, 0x40, 0x87, 0xE8, 0x3E, 0x5A, 0xF9, 0xBF, 0x09, 0x48,
];

/// `IID_IDWriteRenderingParams3` = `{B7924BAA-391B-412A-8C5C-E44CC2D867DC}`.
const IID_IDWRITE_RENDERING_PARAMS3: [u8; 16] = [
    0xAA, 0x4B, 0x92, 0xB7, 0x1B, 0x39, 0x2A, 0x41, 0x8C, 0x5C, 0xE4, 0x4C, 0xC2, 0xD8, 0x67, 0xDC,
];

/// `IID_IDWriteGlyphRunAnalysis` = `{7D97DBF7-E085-42D4-81E3-6A883BDED118}`.
const IID_IDWRITE_GLYPH_RUN_ANALYSIS: [u8; 16] = [
    0xF7, 0xDB, 0x97, 0x7D, 0x85, 0xE0, 0xD4, 0x42, 0x81, 0xE3, 0x6A, 0x88, 0x3B, 0xDE, 0xD1, 0x18,
];

/// `IID_IDWriteLocalizedStrings` = `{08256209-099A-4B34-B86D-C22B110E7771}`.
const IID_IDWRITE_LOCALIZED_STRINGS: [u8; 16] = [
    0x09, 0x62, 0x25, 0x08, 0x9A, 0x09, 0x34, 0x4B, 0xB8, 0x6D, 0xC2, 0x2B, 0x11, 0x0E, 0x77, 0x71,
];

/// `IID_IDWriteFactory1` = `{30572F99-DAC6-41DB-A16E-0486307E606A}`.
const IID_IDWRITE_FACTORY1: [u8; 16] = [
    0x99, 0x2F, 0x57, 0x30, 0xC6, 0xDA, 0xDB, 0x41, 0xA1, 0x6E, 0x04, 0x86, 0x30, 0x7E, 0x60, 0x6A,
];

/// `IID_IDWriteFactory2` = `{0439FC60-CA44-4994-8DEE-3A9AF7B732EC}`.
const IID_IDWRITE_FACTORY2: [u8; 16] = [
    0x60, 0xFC, 0x39, 0x04, 0x44, 0xCA, 0x94, 0x49, 0x8D, 0xEE, 0x3A, 0x9A, 0xF7, 0xB7, 0x32, 0xEC,
];

/// `IID_IDWriteFactory3` = `{9A1B41C3-D3BB-466A-87FC-FE67556A3B65}`.
const IID_IDWRITE_FACTORY3: [u8; 16] = [
    0xC3, 0x41, 0x1B, 0x9A, 0xBB, 0xD3, 0x6A, 0x46, 0x87, 0xFC, 0xFE, 0x67, 0x55, 0x6A, 0x3B, 0x65,
];

/// `IID_IDWriteFactory4` = `{4B0B5BD3-0797-4549-8AC5-FE915CC53856}`.
const IID_IDWRITE_FACTORY4: [u8; 16] = [
    0xD3, 0x5B, 0x0B, 0x4B, 0x97, 0x07, 0x49, 0x45, 0x8A, 0xC5, 0xFE, 0x91, 0x5C, 0xC5, 0x38, 0x56,
];

/// `IID_IDWriteFactory5` = `{958DB99A-BE2A-4F09-AF7D-65189803D1D3}`.
const IID_IDWRITE_FACTORY5: [u8; 16] = [
    0x9A, 0xB9, 0x8D, 0x95, 0x2A, 0xBE, 0x09, 0x4F, 0xAF, 0x7D, 0x65, 0x18, 0x98, 0x03, 0xD1, 0xD3,
];

/// `IID_IDWriteFactory6` = `{F3744D80-21F7-42EB-B35D-995BC72FC223}`.
const IID_IDWRITE_FACTORY6: [u8; 16] = [
    0x80, 0x4D, 0x74, 0xF3, 0xF7, 0x21, 0xEB, 0x42, 0xB3, 0x5D, 0x99, 0x5B, 0xC7, 0x2F, 0xC2, 0x23,
];

/// `IID_IDWriteFontCollection1` = `{53585141-D9F8-4095-8321-D73CF6BD116C}`.
const IID_IDWRITE_FONT_COLLECTION1: [u8; 16] = [
    0x41, 0x51, 0x58, 0x53, 0xF8, 0xD9, 0x95, 0x40, 0x83, 0x21, 0xD7, 0x3C, 0xF6, 0xBD, 0x11, 0x6C,
];

/// `IID_IDWriteFontCollection2` = `{514039C6-4617-4064-BF8B-92EA83E506E0}`.
const IID_IDWRITE_FONT_COLLECTION2: [u8; 16] = [
    0xC6, 0x39, 0x40, 0x51, 0x17, 0x46, 0x64, 0x40, 0xBF, 0x8B, 0x92, 0xEA, 0x83, 0xE5, 0x06, 0xE0,
];

/// `IID_IDWriteFontList` = `{1A0D8438-1D97-4EC1-AEF9-A2FB86ED6ACB}`.
const IID_IDWRITE_FONT_LIST: [u8; 16] = [
    0x38, 0x84, 0x0D, 0x1A, 0x97, 0x1D, 0xC1, 0x4E, 0xAE, 0xF9, 0xA2, 0xFB, 0x86, 0xED, 0x6A, 0xCB,
];

/// `IID_IDWriteFontList1` = `{DA20D8EF-812A-4C43-9802-62EC4ABD7ADE}`.
const IID_IDWRITE_FONT_LIST1: [u8; 16] = [
    0xEF, 0xD8, 0x20, 0xDA, 0x2A, 0x81, 0x43, 0x4C, 0x98, 0x02, 0x62, 0xEC, 0x4A, 0xBD, 0x7A, 0xDE,
];

/// `IID_IDWriteFontList2` = `{C0763A34-77AF-445A-B735-08C37B0A5BF5}`.
const IID_IDWRITE_FONT_LIST2: [u8; 16] = [
    0x34, 0x3A, 0x76, 0xC0, 0xAF, 0x77, 0x5A, 0x44, 0xB7, 0x35, 0x08, 0xC3, 0x7B, 0x0A, 0x5B, 0xF5,
];

/// `IID_IDWriteFontFamily1` = `{DA20D8EF-812A-4C43-9802-62EC4ABD7ADF}`.
const IID_IDWRITE_FONT_FAMILY1: [u8; 16] = [
    0xEF, 0xD8, 0x20, 0xDA, 0x2A, 0x81, 0x43, 0x4C, 0x98, 0x02, 0x62, 0xEC, 0x4A, 0xBD, 0x7A, 0xDF,
];

/// `IID_IDWriteFontFamily2` = `{3ED49E77-A398-4261-B9CF-C126C2131EF3}`.
const IID_IDWRITE_FONT_FAMILY2: [u8; 16] = [
    0x77, 0x9E, 0xD4, 0x3E, 0x98, 0xA3, 0x61, 0x42, 0xB9, 0xCF, 0xC1, 0x26, 0xC2, 0x13, 0x1E, 0xF3,
];

/// `IID_IDWriteFont1` = `{ACD16696-8C14-4F5D-877E-FE3FC1D32738}`.
const IID_IDWRITE_FONT1: [u8; 16] = [
    0x96, 0x66, 0xD1, 0xAC, 0x14, 0x8C, 0x5D, 0x4F, 0x87, 0x7E, 0xFE, 0x3F, 0xC1, 0xD3, 0x27, 0x38,
];

/// `IID_IDWriteFont2` = `{29748ED6-8C9C-4A6A-BE0B-D912E8538944}` — which the
/// Wine IDL also assigns to `IDWriteFont3` (the two interfaces share the GUID).
const IID_IDWRITE_FONT2: [u8; 16] = [
    0xD6, 0x8E, 0x74, 0x29, 0x9C, 0x8C, 0x6A, 0x4A, 0xBE, 0x0B, 0xD9, 0x12, 0xE8, 0x53, 0x89, 0x44,
];

/// `IID_IDWriteFontFace1` = `{A71EFDB4-9FDB-4838-AD90-CFC3BE8C3DAF}`.
const IID_IDWRITE_FONT_FACE1: [u8; 16] = [
    0xB4, 0xFD, 0x1E, 0xA7, 0xDB, 0x9F, 0x38, 0x48, 0xAD, 0x90, 0xCF, 0xC3, 0xBE, 0x8C, 0x3D, 0xAF,
];

/// `IID_IDWriteFontFace2` = `{D8B768FF-64BC-4E66-982B-EC8E87F693F7}`.
const IID_IDWRITE_FONT_FACE2: [u8; 16] = [
    0xFF, 0x68, 0xB7, 0xD8, 0xBC, 0x64, 0x66, 0x4E, 0x98, 0x2B, 0xEC, 0x8E, 0x87, 0xF6, 0x93, 0xF7,
];

/// `IID_IDWriteFontFace3` = `{D37D7598-09BE-4222-A236-2081341CC1F2}`.
const IID_IDWRITE_FONT_FACE3: [u8; 16] = [
    0x98, 0x75, 0x7D, 0xD3, 0xBE, 0x09, 0x22, 0x42, 0xA2, 0x36, 0x20, 0x81, 0x34, 0x1C, 0xC1, 0xF2,
];

/// `IID_IDWriteFontFace4` = `{27F2A904-4EB8-441D-9678-0563F53E3E2F}`.
const IID_IDWRITE_FONT_FACE4: [u8; 16] = [
    0x04, 0xA9, 0xF2, 0x27, 0xB8, 0x4E, 0x1D, 0x44, 0x96, 0x78, 0x05, 0x63, 0xF5, 0x3E, 0x3E, 0x2F,
];

/// `IID_IDWriteFontFace5` = `{98EFF3A5-B667-479A-B145-E2FA5B9FDC29}`.
const IID_IDWRITE_FONT_FACE5: [u8; 16] = [
    0xA5, 0xF3, 0xEF, 0x98, 0x67, 0xB6, 0x9A, 0x47, 0xB1, 0x45, 0xE2, 0xFA, 0x5B, 0x9F, 0xDC, 0x29,
];

/// `IID_IDWriteGdiInterop` = `{1EDD9491-9853-4299-898F-6432983B6F3A}`.
const IID_IDWRITE_GDI_INTEROP: [u8; 16] = [
    0x91, 0x94, 0xD9, 0x1E, 0x53, 0x98, 0x99, 0x42, 0x89, 0x8F, 0x64, 0x32, 0x98, 0x3B, 0x6F, 0x3A,
];

/// `IID_IDWriteNumberSubstitution` = `{14885CC9-BAB0-4F90-B6ED-5C366A2CD03D}`.
const IID_IDWRITE_NUMBER_SUBSTITUTION: [u8; 16] = [
    0xC9, 0x5C, 0x88, 0x14, 0xB0, 0xBA, 0x90, 0x4F, 0xB6, 0xED, 0x5C, 0x36, 0x6A, 0x2C, 0xD0, 0x3D,
];

// ── vtable sizes (`IUnknown` included) ─────────────────────────────────────

/// `IDWriteFactory` up to `IDWriteFactory6`: 24 + 2 + 5 + 9 + 3 + 5 + 7 slots.
const FACTORY_SLOTS: usize = 55;
/// `IDWriteFontCollection` up to `IDWriteFontCollection2`: 7 + 2 + 4 slots.
const COLLECTION_SLOTS: usize = 13;
/// `IDWriteFontList` up to `IDWriteFontList2`: 6 + 3 + 1 slots.
const FONT_LIST_SLOTS: usize = 10;
/// `IDWriteFontFamily` up to `IDWriteFontFamily2`: 6 + 3 + 3 + 2 slots.
const FAMILY_SLOTS: usize = 14;
/// `IDWriteFont` up to `IDWriteFont3`: 14 + 4 + 1 + 5 slots.
const FONT_SLOTS: usize = 24;
/// `IDWriteFontFace` up to `IDWriteFontFace5`: 15 + 12 + 5 + 14 + 4 + 5 slots
/// (plus `IUnknown`). Face4's `GetGlyphImageFormats` overloads follow the
/// current SDK order (4-arg at slot 49, no-arg at slot 50); the old SDK copy
/// under real_exes/msvc has them swapped and must not be trusted here.
const FONT_FACE_SLOTS: usize = 58;
/// `IDWriteGdiInterop`.
const GDI_INTEROP_SLOTS: usize = 8;
/// `IDWriteTextFormat` up to `IDWriteTextFormat1`: 28 + 8 slots.
const TEXT_FORMAT_SLOTS: usize = 36;
/// `IDWriteTextLayout`: the 28 slots of `IDWriteTextFormat` + 39.
const TEXT_LAYOUT_SLOTS: usize = 67;
const TYPOGRAPHY_SLOTS: usize = 6;
/// `IDWriteRenderingParams` up to `IDWriteRenderingParams3`: 8 + 1 + 1 + 1 slots.
const RENDERING_PARAMS_SLOTS: usize = 11;
const GLYPH_RUN_ANALYSIS_SLOTS: usize = 6;
const LOCALIZED_STRINGS_SLOTS: usize = 9;
/// `IDWriteNumberSubstitution` is `IUnknown` alone.
const NUMBER_SUBSTITUTION_SLOTS: usize = 3;

// ── DirectWrite enum values, as the ABI numbers them ───────────────────────

const FONT_WEIGHT_NORMAL: u32 = 400;
const FONT_STYLE_NORMAL: u32 = 0;
const FONT_STYLE_OBLIQUE: u32 = 1;
const FONT_STYLE_ITALIC: u32 = 2;
const FONT_STRETCH_MEDIUM: u32 = 5;
const FONT_FACE_CFF: u32 = 0;
const FONT_FACE_TRUETYPE: u32 = 1;
const TEXT_ALIGNMENT_LEADING: u32 = 0;
/// The last `DWRITE_NUMBER_SUBSTITUTION_METHOD`.
const NUMBER_SUBSTITUTION_TRADITIONAL: u32 = 4;
const PARAGRAPH_ALIGNMENT_NEAR: u32 = 0;
const WORD_WRAPPING_WRAP: u32 = 0;
const WORD_WRAPPING_NO_WRAP: u32 = 1;
const WORD_WRAPPING_EMERGENCY_BREAK: u32 = 2;
const READING_DIRECTION_LTR: u32 = 0;
const FLOW_DIRECTION_TOP_TO_BOTTOM: u32 = 0;
const LINE_SPACING_DEFAULT: u32 = 0;
const LINE_SPACING_UNIFORM: u32 = 1;
const LINE_SPACING_PROPORTIONAL: u32 = 2;
const PIXEL_GEOMETRY_FLAT: u32 = 0;
const RENDERING_MODE_DEFAULT: u32 = 0;
/// `DWRITE_RENDERING_MODE_ALIASED`.
const RENDERING_MODE_ALIASED: u32 = 1;
const RENDERING_MODE_GDI_CLASSIC: u32 = 2;
const RENDERING_MODE_GDI_NATURAL: u32 = 3;
const RENDERING_MODE_NATURAL_SYMMETRIC: u32 = 5;
/// `DWRITE_GRID_FIT_MODE_DISABLED`: the rasterizer runs no hinting.
const GRID_FIT_MODE_DISABLED: u32 = 1;
const MEASURING_MODE_GDI_CLASSIC: u32 = 1;
const MEASURING_MODE_GDI_NATURAL: u32 = 2;
/// `DWRITE_TEXT_ANTIALIAS_MODE_CLEARTYPE`.
const TEXT_ANTIALIAS_MODE_CLEARTYPE: u32 = 0;
/// `DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE`.
const TEXT_ANTIALIAS_MODE_GRAYSCALE: u32 = 1;
/// `DWRITE_TEXTURE_ALIASED_1x1`.
const TEXTURE_ALIASED_1X1: u32 = 0;
/// `DWRITE_TEXTURE_CLEARTYPE_3x1`.
const TEXTURE_CLEARTYPE_3X1: u32 = 1;
/// `DWRITE_GLYPH_IMAGE_FORMATS_TRUETYPE | DWRITE_GLYPH_IMAGE_FORMATS_CFF` —
/// the outline-only formats a plain TrueType/CFF face reports.
const GLYPH_IMAGE_FORMATS_OUTLINE: u32 = 0x1 | 0x2;
/// Upper bound on a guest glyph run's glyph count.
const MAX_RUN_GLYPHS: usize = 1 << 20;
/// Upper bound on one analysis's coverage area, in pixels.
const MAX_ANALYSIS_PIXELS: i64 = 1 << 24;
/// `DWRITE_FONT_FAMILY_MODEL_TYPOGRAPHIC`.
const FONT_FAMILY_MODEL_TYPOGRAPHIC: u32 = 1;
/// `DEFAULT_CHARSET` (`wingdi.h`) — the charset a `LOGFONTW` bridge reports.
const DEFAULT_CHARSET: u8 = 1;
/// `LOGFONTW::lfFaceName` capacity, in `WCHAR`s.
const LF_FACESIZE: usize = 32;
/// Size of the `LOGFONTW` struct the GDI interop fills: five `LONG`s, weight,
/// five bytes, charset, three bytes, and `LF_FACESIZE` `WCHAR`s.
const LOGFONTW_SIZE: usize = 92;
/// `LOGFONTW::lfWeight` offset.
const LOGFONTW_WEIGHT: usize = 16;
/// `LOGFONTW::lfItalic` offset.
const LOGFONTW_ITALIC: usize = 20;
/// `LOGFONTW::lfCharSet` offset.
const LOGFONTW_CHARSET: usize = 23;
/// `LOGFONTW::lfFaceName` offset.
const LOGFONTW_FACENAME: usize = 28;
/// `DWRITE_LOCALITY_LOCAL`: a face WIE has loaded is local (0 is `REMOTE`).
const DWRITE_LOCALITY_LOCAL: u32 = 2;

/// Default `FLOAT` advances are reported in when no system font resolves at
/// all: 0.5 em per character is the average advance of a humanist sans face.
const FALLBACK_ADVANCE_RATIO: f32 = 0.5;
/// Fallback ascent ratio above the baseline when no font resolves.
const FALLBACK_ASCENT_RATIO: f32 = 0.8;
/// Fallback descent ratio below the baseline when no font resolves.
const FALLBACK_DESCENT_RATIO: f32 = 0.2;

/// DirectWrite's own default rendering-params values, reported by
/// `CreateRenderingParams` / `CreateMonitorRenderingParams`.
const DEFAULT_GAMMA: f32 = 1.8;
const DEFAULT_ENHANCED_CONTRAST: f32 = 0.5;
const DEFAULT_GRAYSCALE_ENHANCED_CONTRAST: f32 = 1.0;
const DEFAULT_CLEAR_TYPE_LEVEL: f32 = 1.0;

/// The family DirectWrite's own default text format names, and the synthetic
/// entry a fontless host still has to answer with.
const DEFAULT_FAMILY: &str = "Segoe UI";
/// The locale every `IDWriteLocalizedStrings` WIE builds reports.
const DEFAULT_LOCALE: &str = "en-us";

/// Upper bound on a guest UTF-16 argument read, in units.
const MAX_STRING_UNITS: usize = 32_768;

/// The `.notdef` glyph id — what a font answers for a character it lacks.
const NOTDEF_GLYPH: u16 = 0;

// ── font database ──────────────────────────────────────────────────────────

/// The process-wide system font database (read-only after the first scan).
///
/// Shared with the GDI lane: `gdi32::font_system` owns the scan, and
/// [`prefetch_host_facts`](crate::host_facts::prefetch_host_facts) fills it
/// during session init. The first `IDWriteFactory::GetSystemFontCollection`
/// therefore reads a warm database instead of running its own
/// `load_system_fonts` — one 80 ms scan, under the WinAPI state lock, that
/// every later call on either lane reuses.
fn font_db() -> &'static fontdb::Database {
    crate::gdi32::system_font_db()
}

/// The axis values one face reports, in DirectWrite's numbering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FaceAxes {
    weight: u32,
    style: u32,
    stretch: u32,
}

impl Default for FaceAxes {
    fn default() -> Self {
        Self {
            weight: FONT_WEIGHT_NORMAL,
            style: FONT_STYLE_NORMAL,
            stretch: FONT_STRETCH_MEDIUM,
        }
    }
}

impl FaceAxes {
    /// Sorts faces by how close they are to `wanted`.
    fn distance(self, wanted: Self) -> (bool, u32, u32) {
        (
            self.style != wanted.style,
            self.stretch.abs_diff(wanted.stretch),
            self.weight.abs_diff(wanted.weight),
        )
    }

    /// The DirectWrite axes `info` reports.
    fn of(info: &fontdb::FaceInfo) -> Self {
        Self {
            weight: u32::from(info.weight.0),
            style: match info.style {
                Style::Normal => FONT_STYLE_NORMAL,
                Style::Oblique => FONT_STYLE_OBLIQUE,
                Style::Italic => FONT_STYLE_ITALIC,
            },
            stretch: dwrite_stretch(info.stretch),
        }
    }

    /// A `fontdb` query selecting exactly these axes.
    fn query<'a>(&self, families: &'a [Family<'a>]) -> Query<'a> {
        Query {
            families,
            weight: Weight(u16::try_from(self.weight.min(u32::from(u16::MAX))).unwrap_or(400)),
            stretch: fontdb_stretch(self.stretch),
            style: match self.style {
                FONT_STYLE_ITALIC => Style::Italic,
                FONT_STYLE_OBLIQUE => Style::Oblique,
                _ => Style::Normal,
            },
        }
    }
}

/// Map a `fontdb` stretch onto `DWRITE_FONT_STRETCH`.
///
/// `fontdb::Stretch` is `ttf_parser::Width`, whose `to_number` is already the
/// 1..=9 `DWRITE_FONT_STRETCH` scale (`Normal` is 5 both places), so this is
/// the same numbering and not a lookup.
fn dwrite_stretch(stretch: Stretch) -> u32 {
    u32::from(stretch.to_number())
}

/// Map `DWRITE_FONT_STRETCH` back onto a `fontdb` stretch.
fn fontdb_stretch(stretch: u32) -> Stretch {
    match stretch {
        1 => Stretch::UltraCondensed,
        2 => Stretch::ExtraCondensed,
        3 => Stretch::Condensed,
        4 => Stretch::SemiCondensed,
        6 => Stretch::SemiExpanded,
        7 => Stretch::Expanded,
        8 => Stretch::ExtraExpanded,
        9 => Stretch::UltraExpanded,
        _ => Stretch::Normal,
    }
}

/// The database's spelling of `name`, if it has a face with that family.
///
/// `fontdb` compares `Family::Name` with an exact string compare, so a guest's
/// `"helvetica"` cannot reach a capitalized `"Helvetica"` face without this
/// canonicalization step.
fn canonical_family<'a>(db: &'a fontdb::Database, name: &str) -> Option<&'a str> {
    db.faces()
        .flat_map(|face| &face.families)
        .map(|(family, _)| family.as_str())
        .find(|family| family.eq_ignore_ascii_case(name))
}

/// The system's font families: deduplicated case-insensitively, sorted.
///
/// A live font database can legitimately be empty, and a collection with zero
/// families makes every `CreateTextFormat` fail; the synthetic entry keeps the
/// collection's shape valid. Face lookup then falls back to the database's
/// generic sans-serif, so text still measures against a real font whenever one
/// is installed.
fn system_family_list() -> &'static [String] {
    static NAMES: OnceLock<Vec<String>> = OnceLock::new();
    NAMES.get_or_init(|| family_names(font_db()))
}

fn family_names(db: &fontdb::Database) -> Vec<String> {
    let mut names = Vec::new();
    let mut seen: HashSet<String> = HashSet::default();
    for face in db.faces() {
        let Some((family, _)) = face.families.first() else {
            continue;
        };
        if seen.insert(family.to_lowercase()) {
            names.push(family.clone());
        }
    }
    names.sort();
    if names.is_empty() {
        names.push(DEFAULT_FAMILY.to_owned());
    }
    names
}

/// Every face the database files under `family`, as DirectWrite axis values.
///
/// An unknown family — a guest asking for `"Segoe UI"` on a host that has no
/// such face — reports the one default face, which is what the `"Segoe UI"`
/// fallback in [`system_family_list`] promised.
fn family_faces(family: &str) -> Vec<FaceAxes> {
    let db = font_db();
    let mut faces: Vec<FaceAxes> = db
        .faces()
        .filter(|face| {
            face.families
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(family))
        })
        .map(FaceAxes::of)
        .collect();
    faces.sort_by_key(|axes| (axes.weight, axes.style, axes.stretch));
    faces.dedup();
    if faces.is_empty() {
        faces.push(FaceAxes::default());
    }
    faces
}

/// Resolve `family` + axes to a face id, falling back to the database's generic
/// sans-serif when the family is unknown.
///
/// Every font face call asks, and the answer takes a walk over all installed
/// fonts, so it is kept. The database never changes.
fn resolve_face(family: &str, axes: FaceAxes) -> Option<fontdb::ID> {
    type Resolved = HashMap<String, Vec<(FaceAxes, Option<fontdb::ID>)>>;
    static RESOLVED: OnceLock<Mutex<Resolved>> = OnceLock::new();
    let mut resolved = RESOLVED
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, id)) = resolved
        .get(family)
        .and_then(|faces| faces.iter().find(|(known, _)| *known == axes))
    {
        return *id;
    }
    let id = query_face(family, axes);
    resolved
        .entry(family.to_owned())
        .or_default()
        .push((axes, id));
    id
}

fn query_face(family: &str, axes: FaceAxes) -> Option<fontdb::ID> {
    let db = font_db();
    if let Some(canonical) = canonical_family(db, family) {
        let names = [Family::Name(canonical)];
        if let Some(id) = db.query(&axes.query(&names)) {
            return Some(id);
        }
    }
    let generic = [Family::SansSerif];
    db.query(&axes.query(&generic))
}

/// Whether two family + axes pairs name the same font, which is what `Equals`
/// answers. Object identity is not enough: every `CreateFontFace` forges a new
/// object, and Skia keys its typeface cache on this comparison, so a pointer
/// test makes it load one more copy of the file per lookup.
fn same_face(a: (&str, FaceAxes), b: (&str, FaceAxes)) -> bool {
    a.1 == b.1 && (a.0 == b.0 || resolve_face(a.0, a.1) == resolve_face(b.0, b.1))
}

/// The subfamily name the axes spell, such as `Semibold Italic`: the database
/// drops the name-table entry, so it is rebuilt from the values it kept.
fn style_name(axes: FaceAxes) -> String {
    let weight = match axes.weight {
        0..=149 => "Thin",
        150..=249 => "ExtraLight",
        250..=349 => "Light",
        350..=449 => "",
        450..=549 => "Medium",
        550..=649 => "Semibold",
        650..=749 => "Bold",
        750..=849 => "ExtraBold",
        _ => "Black",
    };
    // DWRITE_FONT_STYLE: 1 oblique, 2 italic.
    let slant = match axes.style {
        1 => "Oblique",
        2 => "Italic",
        _ => "",
    };
    match (weight, slant) {
        ("", "") => "Regular".to_owned(),
        ("", only) | (only, "") => only.to_owned(),
        (weight, slant) => format!("{weight} {slant}"),
    }
}

/// The `DWRITE_INFORMATIONAL_STRING_ID` strings the font database carries.
fn informational_string(face: &FontFaceRecord, id: u32) -> Option<String> {
    let (family, axes) = (&face.family, face.axes);
    match id {
        // WIN32_FAMILY_NAMES, TYPOGRAPHIC_FAMILY_NAMES
        11 | 13 => Some(family.clone()),
        // WIN32_SUBFAMILY_NAMES, TYPOGRAPHIC_SUBFAMILY_NAMES
        12 | 14 => Some(style_name(axes)),
        // FULL_NAME
        16 => Some(match style_name(axes).as_str() {
            "Regular" => family.clone(),
            style => format!("{family} {style}"),
        }),
        // POSTSCRIPT_NAME
        17 => face.post_script_name(),
        _ => None,
    }
}

/// `GetInformationalStrings(id, ppStrings, exists)`: an absent string is a
/// success with `exists` cleared, not an error.
fn finish_informational_strings(
    ctx: &mut HandlerContext<'_>,
    face: &FontFaceRecord,
) -> Result<WinApiHandlerResult> {
    let id = read_u32_arg(ctx, 1)?;
    let strings_out = arg(&mut *ctx.engine, 2)?;
    let exists_out = arg(&mut *ctx.engine, 3)?;
    if strings_out == 0 || exists_out == 0 {
        return ctx.finish(E_POINTER);
    }
    let text = informational_string(face, id);
    write_u32(&mut *ctx.engine, exists_out, u32::from(text.is_some()))?;
    let Some(text) = text else {
        write_u64(&mut *ctx.engine, strings_out, 0)?;
        return ctx.finish(S_OK);
    };
    finish_object(
        ctx,
        2,
        HostComIface::DWriteLocalizedStrings,
        LOCALIZED_STRINGS_SLOTS,
        ObjectRecord::LocalizedStrings(LocalizedStringsRecord::single(text)),
    )
}

/// The loaded font for `family` + axes, or `None` on a host with no fonts.
fn font_for(family: &str, axes: FaceAxes) -> Option<FontArc> {
    resolve_face(family, axes).and_then(crate::gdi32::load_face)
}

/// The face index inside its font file (`IDWriteFontFace::GetIndex`).
fn face_index(id: fontdb::ID) -> u32 {
    font_db().face(id).map_or(0, |info| info.index)
}

/// Whether the face's outlines are CFF (`OTTO`) rather than TrueType glyf.
fn face_type(id: fontdb::ID) -> u32 {
    font_db()
        .with_face_data(id, |data, _index| outline_type(data))
        .unwrap_or(FONT_FACE_TRUETYPE)
}

/// The `DWRITE_FONT_FACE_TYPE` a font file's magic number implies.
fn outline_type(data: &[u8]) -> u32 {
    if data.starts_with(b"OTTO") {
        FONT_FACE_CFF
    } else {
        FONT_FACE_TRUETYPE
    }
}

/// The face's PostScript name, when it has one.
fn post_script_name(id: fontdb::ID) -> Option<String> {
    font_db()
        .face(id)
        .map(|info| info.post_script_name.clone())
        .filter(|name| !name.is_empty())
}

// ── design-unit metrics ────────────────────────────────────────────────────

/// `DWRITE_FONT_METRICS`, in design units, as `ab_glyph` reports them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FontMetrics {
    design_units_per_em: u16,
    ascent: u16,
    descent: u16,
    line_gap: u16,
    cap_height: u16,
    x_height: u16,
    underline_position: i16,
    underline_thickness: u16,
    strikethrough_position: i16,
    strikethrough_thickness: u16,
}

impl FontMetrics {
    /// Encode as the 20-byte `DWRITE_FONT_METRICS` the guest reads.
    fn to_bytes(self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(20);
        for field in [
            self.design_units_per_em,
            self.ascent,
            self.descent,
            self.line_gap,
            self.cap_height,
            self.x_height,
        ] {
            bytes.extend_from_slice(&field.to_le_bytes());
        }
        bytes.extend_from_slice(&self.underline_position.to_le_bytes());
        bytes.extend_from_slice(&self.underline_thickness.to_le_bytes());
        bytes.extend_from_slice(&self.strikethrough_position.to_le_bytes());
        bytes.extend_from_slice(&self.strikethrough_thickness.to_le_bytes());
        bytes
    }
}

/// Round a design-unit value into a `u16`, clamped at both ends.
fn design_u16(value: f32) -> u16 {
    if !value.is_finite() {
        return 0;
    }
    let rounded = value.round();
    if rounded <= 0.0 {
        0
    } else if rounded >= f32::from(u16::MAX) {
        u16::MAX
    } else {
        rounded as u16
    }
}

/// Round a signed design-unit value into an `i16`, clamped at both ends.
fn design_i16(value: f32) -> i16 {
    if !value.is_finite() {
        return 0;
    }
    let rounded = value.round();
    if rounded <= f32::from(i16::MIN) {
        i16::MIN
    } else if rounded >= f32::from(i16::MAX) {
        i16::MAX
    } else {
        rounded as i16
    }
}

/// The top of a glyph's outline in design units above the baseline.
fn glyph_top(font: &FontArc, ch: char) -> Option<f32> {
    font.outline(font.glyph_id(ch))
        .map(|outline| outline.bounds.max.y)
}

/// The 20-byte design-unit metrics of one loaded font.
///
/// DirectWrite prefers the `OS/2` table over Apple's `hhea`: when
/// `fsSelection`'s `USE_TYPO_METRICS` bit (0x0080) is set it uses
/// `sTypoAscender`/`sTypoDescender`/`sTypoLineGap`; otherwise it uses
/// `usWinAscent`/`usWinDescent` with `lineGap` derived from `hhea`. On macOS
/// fonts like `Helvetica.ttc`, `hhea.ascender` (1577) is 369 units shorter than
/// `usWinAscent` (1946), which shifts text upward in CSS flex/button boxes.
fn font_metrics_for(font: &FontArc, os2: Option<&[u8]>) -> FontMetrics {
    let design_units_per_em = font.units_per_em().unwrap_or(1000.0).max(1.0);
    let upem = design_units_per_em;
    let hhea_asc = font.ascent_unscaled();
    let hhea_desc = -font.descent_unscaled();
    let hhea_gap = font.line_gap_unscaled();
    let (mut ascent, mut descent, mut line_gap) = (
        design_u16(hhea_asc),
        design_u16(hhea_desc),
        design_u16(hhea_gap),
    );
    let mut cap_height = glyph_top(font, 'H').map_or(0, design_u16);
    let mut x_height = glyph_top(font, 'x').map_or(0, design_u16);
    if let Some(table) = os2
        && table.len() >= 78
    {
        let u16_at = |at: usize| u16::from_be_bytes([table[at], table[at + 1]]);
        let i16_at = |at: usize| i16::from_be_bytes([table[at], table[at + 1]]);
        let version = u16_at(0);
        let fs_selection = u16_at(62);
        const USE_TYPO_METRICS: u16 = 0x0080;
        if fs_selection & USE_TYPO_METRICS != 0 {
            let typo_asc = i16_at(68);
            let typo_desc = i16_at(70);
            let typo_gap = i16_at(72);
            if typo_asc > 0 {
                ascent = typo_asc as u16;
                descent = (-i32::from(typo_desc)).clamp(0, i32::from(u16::MAX)) as u16;
                line_gap = i32::from(typo_gap).clamp(0, i32::from(u16::MAX)) as u16;
            }
        } else {
            let win_asc = u16_at(74);
            let win_desc = u16_at(76);
            if win_asc > 0 || win_desc > 0 {
                ascent = win_asc;
                descent = win_desc;
                let hhea_total = hhea_asc + hhea_desc + hhea_gap;
                let win_total = f32::from(win_asc) + f32::from(win_desc);
                line_gap = design_u16((hhea_total - win_total).max(0.0));
            }
        }
        if version >= 2 && table.len() >= 90 {
            let sx = i16_at(86);
            let sc = i16_at(88);
            if sx > 0 {
                x_height = sx as u16;
            }
            if sc > 0 {
                cap_height = sc as u16;
            }
        }
    }
    FontMetrics {
        design_units_per_em: design_u16(design_units_per_em),
        ascent,
        descent,
        line_gap,
        cap_height,
        x_height,
        underline_position: design_i16(-upem * 0.10),
        underline_thickness: design_u16(upem * 0.05).max(1),
        strikethrough_position: design_i16(upem * 0.26),
        strikethrough_thickness: design_u16(upem * 0.05).max(1),
    }
}

/// `DWRITE_GLYPH_METRICS` for one glyph, in design units.
///
/// `is_sideways` reports the horizontal metrics DirectWrite reports for a
/// sideways run too: WIE lays text out horizontally only, and a vertical
/// advance derived from the em square is what a horizontal-metrics-only font
/// gives DirectWrite itself.
fn glyph_metrics_for(font: &FontArc, glyph: u16) -> Vec<u8> {
    let ascent = design_u16(font.ascent_unscaled());
    let descent = design_u16(-font.descent_unscaled());
    let id = ab_glyph::GlyphId(glyph);
    let advance_width = design_u16(font.h_advance_unscaled(id));
    let left_side_bearing = design_i16(font.h_side_bearing_unscaled(id));
    let bounds = font.outline(id).map(|outline| outline.bounds);
    let width = bounds.map_or(0.0, |rect| rect.width());
    let top = bounds.map_or(0.0, |rect| rect.max.y);
    let advance_height = u32::from(ascent) + u32::from(descent);
    let top_side_bearing = design_i16(f32::from(ascent) - top);
    // `DWRITE_GLYPH_METRICS` is seven 4-byte fields (leftSideBearing,
    // advanceWidth, rightSideBearing, topSideBearing, advanceHeight,
    // bottomSideBearing, verticalOriginY); narrower encodings shift every
    // field the guest reads after the first.
    let right_side_bearing = i32::from(advance_width)
        .saturating_sub(i32::from(left_side_bearing))
        .saturating_sub(i32::from(design_i16(width)));
    let mut bytes = Vec::with_capacity(28);
    bytes.extend_from_slice(&i32::from(left_side_bearing).to_le_bytes());
    bytes.extend_from_slice(&u32::from(advance_width).to_le_bytes());
    bytes.extend_from_slice(&right_side_bearing.max(0).to_le_bytes());
    bytes.extend_from_slice(&i32::from(top_side_bearing).to_le_bytes());
    bytes.extend_from_slice(&advance_height.to_le_bytes());
    bytes.extend_from_slice(&0_i32.to_le_bytes());
    bytes.extend_from_slice(&i32::from(ascent).to_le_bytes());
    bytes
}

// ── layout measurement ─────────────────────────────────────────────────────

/// One character of a measured string: its unit range and advance.
#[derive(Debug, Clone, Copy)]
struct CharCell {
    ch: char,
    /// First UTF-16 unit of the character.
    unit: usize,
    /// UTF-16 units the character occupies — 1, or 2 for a surrogate pair.
    len: usize,
    /// Advance width at the layout's font size, in DIPs.
    advance: f32,
}

/// One laid-out line: a UTF-16 range plus the widths it reports.
#[derive(Debug, Clone, Copy, Default)]
struct LaidLine {
    /// First UTF-16 unit of the line.
    start: usize,
    /// One past the line's last unit, its trailing newline included.
    end: usize,
    /// Units at the end of the range that are trailing whitespace.
    trailing_whitespace: usize,
    /// Units at the end of the range that are a hard newline (`\r\n` counts 2).
    newline: usize,
    /// Advance width excluding trailing whitespace, in DIPs.
    width: f32,
    /// Advance width including trailing whitespace, in DIPs.
    width_including_trailing: f32,
}

/// Decode the character at `index` with its UTF-16 length.
fn decode_next(units: &[u16], index: usize) -> Option<(char, usize)> {
    let unit = *units.get(index)?;
    if (0xD800..0xDC00).contains(&unit)
        && let Some(low) = units.get(index.saturating_add(1))
        && (0xDC00..0xE000).contains(low)
    {
        let high_bits = u32::from(unit - 0xD800);
        let low_bits = u32::from(*low - 0xDC00);
        let scalar = 0x1_0000 + (high_bits << 10) + low_bits;
        return Some((
            char::from_u32(scalar).unwrap_or(char::REPLACEMENT_CHARACTER),
            2,
        ));
    }
    Some((
        char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER),
        1,
    ))
}

/// Whether a character is a hard line break.
fn is_line_break(ch: char) -> bool {
    matches!(ch, '\r' | '\n')
}

/// Whether a character is a soft break opportunity.
fn is_break_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t')
}

/// Split one hard line's character range into wrapped ranges.
///
/// A range whose prefix width exceeds `max_width` breaks at its last space or
/// tab; with no break opportunity it breaks at the overflowing character — the
/// emergency break `DWRITE_WORD_WRAPPING_WRAP` performs — so an unbreakable
/// run still reports the width DirectWrite would give it.
fn wrap_range(
    cells: &[CharCell],
    prefix: &[f32],
    start: usize,
    end: usize,
    max_width: f32,
    wrap: bool,
) -> Vec<(usize, usize)> {
    if start >= end {
        return Vec::new();
    }
    if !wrap || max_width <= 0.0 || !max_width.is_finite() {
        return vec![(start, end)];
    }
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut line_start = start;
    let mut last_break: Option<usize> = None;
    let mut index = start;
    while index < end {
        let from = prefix.get(line_start).copied().unwrap_or(0.0);
        let to = prefix.get(index.saturating_add(1)).copied().unwrap_or(from);
        if to - from > max_width && index > line_start {
            let brk = match last_break {
                Some(brk) if brk > line_start => brk,
                _ => index,
            };
            lines.push((line_start, brk));
            line_start = brk;
            last_break = None;
            continue;
        }
        if is_break_space(cells[index].ch) {
            last_break = Some(index.saturating_add(1));
        }
        index = index.saturating_add(1);
    }
    if line_start < end {
        lines.push((line_start, end));
    }
    lines
}

/// Split `units` into laid-out lines.
fn lay_out<F>(units: &[u16], max_width: f32, wrap: bool, mut advance: F) -> Vec<LaidLine>
where
    F: FnMut(char) -> f32,
{
    let mut cells: Vec<CharCell> = Vec::new();
    let mut unit_index = 0usize;
    while let Some((ch, len)) = decode_next(units, unit_index) {
        cells.push(CharCell {
            ch,
            unit: unit_index,
            len,
            advance: advance(ch),
        });
        unit_index = unit_index.saturating_add(len);
    }
    let mut prefix: Vec<f32> = Vec::with_capacity(cells.len().saturating_add(1));
    prefix.push(0.0);
    for cell in &cells {
        let last = prefix.last().copied().unwrap_or(0.0);
        prefix.push(last + cell.advance);
    }

    let mut lines: Vec<LaidLine> = Vec::new();
    let mut range_start = 0usize;
    let mut cursor = 0usize;
    loop {
        let at_end = cursor >= cells.len();
        let newline = !at_end && is_line_break(cells[cursor].ch);
        if !at_end && !newline {
            cursor = cursor.saturating_add(1);
            continue;
        }
        // A `\r\n` pair is one break spanning two cells: the units and the
        // cells the line consumes both count two.
        let (newline_units, newline_cells) = if newline {
            let mut units = cells[cursor].len;
            let mut consumed = 1usize;
            if cells[cursor].ch == '\r'
                && let Some(next) = cells.get(cursor.saturating_add(1))
                && next.ch == '\n'
            {
                units = units.saturating_add(next.len);
                consumed = consumed.saturating_add(1);
            }
            (units, consumed)
        } else {
            (0, 0)
        };
        let wrapped = wrap_range(&cells, &prefix, range_start, cursor, max_width, wrap);
        let content_start = cells.get(range_start).map_or(units.len(), |cell| cell.unit);
        if wrapped.is_empty() {
            let mut line = LaidLine {
                start: content_start,
                end: content_start,
                ..LaidLine::default()
            };
            line.newline = newline_units;
            line.end = content_start.saturating_add(newline_units);
            lines.push(line);
        } else {
            let count = wrapped.len();
            for (position, (from, to)) in wrapped.into_iter().enumerate() {
                let start = cells.get(from).map_or(content_start, |cell| cell.unit);
                let end = to
                    .checked_sub(1)
                    .and_then(|last| cells.get(last))
                    .map_or(start, |cell| cell.unit.saturating_add(cell.len));
                let mut trailing_units = 0usize;
                let mut scan = to;
                while scan > from {
                    scan -= 1;
                    if !is_break_space(cells[scan].ch) {
                        break;
                    }
                    trailing_units = trailing_units.saturating_add(cells[scan].len);
                }
                let content_cells = to
                    .saturating_sub(from)
                    .saturating_sub(trailing_units.min(to.saturating_sub(from)));
                let width_from = prefix.get(from).copied().unwrap_or(0.0);
                let width_to_content = prefix
                    .get(from.saturating_add(content_cells))
                    .copied()
                    .unwrap_or(width_from);
                let width_to_end = prefix.get(to).copied().unwrap_or(width_from);
                let mut line = LaidLine {
                    start,
                    end,
                    trailing_whitespace: trailing_units,
                    newline: 0,
                    width: (width_to_content - width_from).max(0.0),
                    width_including_trailing: (width_to_end - width_from).max(0.0),
                };
                if position.saturating_add(1) == count {
                    line.newline = newline_units;
                    line.end = end.saturating_add(newline_units);
                }
                lines.push(line);
            }
        }
        cursor = cursor.saturating_add(newline_cells);
        range_start = cursor;
        if at_end {
            break;
        }
    }
    if lines.is_empty() {
        lines.push(LaidLine::default());
    }
    lines
}

/// One font's px metrics at a layout's font size.
#[derive(Debug, Clone, Copy)]
struct FontScale {
    /// DIPs per design unit.
    per_unit: f32,
    ascent: f32,
    /// Positive magnitude below the baseline.
    descent: f32,
    line_gap: f32,
}

impl FontScale {
    /// The scale a host with no resolvable font reports.
    fn fallback(font_size: f32) -> Self {
        Self {
            per_unit: 0.0,
            ascent: font_size * FALLBACK_ASCENT_RATIO,
            descent: font_size * FALLBACK_DESCENT_RATIO,
            line_gap: 0.0,
        }
    }
}

/// The px metrics of `font` at `font_size`, in DIPs.
fn font_scale(font: &FontArc, font_size: f32) -> FontScale {
    let upem = font
        .units_per_em()
        .filter(|upem| *upem > 0.0)
        .unwrap_or(1000.0);
    let per_unit = font_size / upem;
    FontScale {
        per_unit,
        ascent: (font.ascent_unscaled() * per_unit).max(0.0),
        descent: (-font.descent_unscaled() * per_unit).max(0.0),
        line_gap: (font.line_gap_unscaled() * per_unit).max(0.0),
    }
}

/// A measured layout: the lines plus every px value the getters report.
#[derive(Debug, Clone, Default)]
struct LaidOut {
    lines: Vec<LaidLine>,
    /// Widest line excluding trailing whitespace, in DIPs.
    width: f32,
    /// Widest line including trailing whitespace, in DIPs.
    width_including_trailing: f32,
    line_height: f32,
    ascent: f32,
}

impl LaidOut {
    /// Total layout height, in DIPs.
    fn height(&self) -> f32 {
        self.line_height * self.lines.len() as f32
    }

    /// The line containing `text_position` (the last line at or past the end).
    fn line_of(&self, text_position: usize) -> usize {
        for (index, line) in self.lines.iter().enumerate() {
            if text_position < line.end {
                return index;
            }
        }
        self.lines.len().saturating_sub(1)
    }
}

/// The font one stretch of a layout is set in.
struct StyleFont {
    /// One past the stretch's last UTF-16 unit.
    end: usize,
    font: Option<FontArc>,
    scale: FontScale,
    font_size: f32,
}

impl StyleFont {
    fn new(end: usize, format: &TextFormatRecord) -> Self {
        let font = format.face().font();
        let scale = match &font {
            Some(font) => font_scale(font, format.font_size),
            None => FontScale::fallback(format.font_size),
        };
        Self {
            end,
            font,
            scale,
            font_size: format.font_size,
        }
    }

    fn advance(&self, ch: char) -> f32 {
        match &self.font {
            Some(font) => font.h_advance_unscaled(font.glyph_id(ch)) * self.scale.per_unit,
            None => self.font_size * FALLBACK_ADVANCE_RATIO,
        }
    }
}

/// The fonts of a layout, in text order; never empty.
fn style_fonts(format: &TextFormatRecord, spans: &[StyleSpan]) -> Vec<StyleFont> {
    if spans.is_empty() {
        return vec![StyleFont::new(usize::MAX, format)];
    }
    spans
        .iter()
        .map(|span| StyleFont::new(span.end, &span.format))
        .collect()
}

/// Measure `units` in `format` and its per-range `spans`, wrapping at
/// `max_width`.
///
/// shortcut: a character its font lacks is measured as that font's `.notdef`
/// although `Draw` substitutes another font; share `text_draw`'s itemization if
/// a guest's caret drifts in mixed-script text.
fn measure(
    units: &[u16],
    format: &TextFormatRecord,
    spans: &[StyleSpan],
    max_width: f32,
) -> LaidOut {
    let fonts = style_fonts(format, spans);
    let wrap = matches!(
        format.word_wrapping,
        WORD_WRAPPING_WRAP | WORD_WRAPPING_EMERGENCY_BREAK
    );
    let mut unit = 0usize;
    // `lay_out` asks for every character once, in order.
    let lines = lay_out(units, max_width, wrap, |ch| {
        let font = fonts.iter().find(|font| unit < font.end);
        unit = unit.saturating_add(ch.len_utf16());
        font.map_or(0.0, |font| font.advance(ch))
    });
    let tallest = |pick: fn(&FontScale) -> f32| {
        fonts
            .iter()
            .map(|font| pick(&font.scale))
            .fold(0.0_f32, f32::max)
    };
    let scale = FontScale {
        per_unit: 0.0,
        ascent: tallest(|scale| scale.ascent),
        descent: tallest(|scale| scale.descent),
        line_gap: tallest(|scale| scale.line_gap),
    };
    let natural_height = scale.ascent + scale.descent + scale.line_gap;
    let line_height = match format.line_spacing_method {
        LINE_SPACING_UNIFORM if format.line_spacing > 0.0 => format.line_spacing,
        LINE_SPACING_PROPORTIONAL => natural_height * format.line_spacing.max(0.1),
        _ => natural_height,
    };
    let ascent = if line_height > 0.0 {
        scale.ascent.min(line_height)
    } else {
        0.0
    };
    LaidOut {
        width: lines.iter().map(|line| line.width).fold(0.0_f32, f32::max),
        width_including_trailing: lines
            .iter()
            .map(|line| line.width_including_trailing)
            .fold(0.0_f32, f32::max),
        line_height,
        ascent,
        lines,
    }
}

// ── object records ─────────────────────────────────────────────────────────

/// One `IDWriteFontCollection`: the family names it enumerated.
#[derive(Debug, Clone, Default)]
struct CollectionRecord {
    /// `None` for the system collection, whose names are read when first asked
    /// for: a guest fetches the collection at startup, holding up every other
    /// guest thread for as long as the call takes, and looks into it later.
    families: Option<Vec<String>>,
    /// The faces of a custom collection; empty for the system one, whose faces
    /// the font database enumerates.
    custom: Arc<[FontFaceRecord]>,
}

impl CollectionRecord {
    /// A collection of exactly `faces`.
    fn of(faces: Vec<FontFaceRecord>) -> Self {
        let mut families: Vec<String> = faces.iter().map(|face| face.family.clone()).collect();
        families.sort();
        families.dedup();
        Self {
            families: Some(families),
            custom: faces.into(),
        }
    }

    /// The family names, sorted.
    fn families(&self) -> &[String] {
        self.families
            .as_deref()
            .unwrap_or_else(|| system_family_list())
    }

    /// The family at `index` of the collection object `this`.
    fn family(&self, this: u64, index: u32) -> Option<FamilyRecord> {
        let name = self.families().get(usize::try_from(index).ok()?)?;
        let faces = if self.custom.is_empty() {
            system_faces(name)
        } else {
            self.custom
                .iter()
                .filter(|face| face.family == *name)
                .cloned()
                .collect()
        };
        Some(FamilyRecord {
            collection: this,
            name: name.clone(),
            faces,
        })
    }
}

/// The installed faces of `family`.
fn system_faces(family: &str) -> Vec<FontFaceRecord> {
    family_faces(family)
        .into_iter()
        .map(|axes| FontFaceRecord {
            family: family.to_owned(),
            axes,
            custom: None,
        })
        .collect()
}

/// One `IDWriteFontList`: the fonts a `GetMatchingFonts` returned.
#[derive(Debug, Clone, Default)]
struct ListRecord {
    /// Collection the list came from (its `GetFontCollection` answer).
    collection: u64,
    fonts: Vec<FontFaceRecord>,
}

/// One `IDWriteFontFamily`.
#[derive(Debug, Clone, Default)]
struct FamilyRecord {
    /// Collection the family came from (its `GetFontCollection` answer).
    collection: u64,
    name: String,
    /// The faces the family enumerates, in `GetFont(index)` order.
    faces: Vec<FontFaceRecord>,
}

/// One `IDWriteFont` or `IDWriteFontFace`: which face it is.
#[derive(Debug, Clone, Default)]
struct FontFaceRecord {
    family: String,
    axes: FaceAxes,
    /// Set when the face comes from bytes the guest supplied; `family` and
    /// `axes` then describe it instead of selecting it.
    custom: Option<CustomFace>,
}

/// One face of a guest-supplied font file.
#[derive(Debug, Clone)]
struct CustomFace {
    file: Arc<custom_font::CustomFile>,
    index: u32,
}

impl CustomFace {
    fn loaded(&self) -> Option<&custom_font::LoadedFace> {
        self.file.face(self.index)
    }
}

impl FontFaceRecord {
    fn font(&self) -> Option<FontArc> {
        match &self.custom {
            Some(custom) => custom.loaded().map(|face| face.font.clone()),
            None => font_for(&self.family, self.axes),
        }
    }

    /// The code points the face covers. A CJK face takes milliseconds to walk,
    /// so a system face's answer is kept.
    fn unicode_ranges(&self) -> Arc<[(u32, u32)]> {
        type Known = HashMap<fontdb::ID, Arc<[(u32, u32)]>>;
        static KNOWN: OnceLock<Mutex<Known>> = OnceLock::new();
        let compute = || self.font().as_ref().map(unicode_ranges).unwrap_or_default();
        if self.custom.is_some() {
            return compute().into();
        }
        let Some(id) = resolve_face(&self.family, self.axes) else {
            return Arc::default();
        };
        let mut known = KNOWN
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(known.entry(id).or_insert_with(|| compute().into()))
    }

    /// `DWRITE_FONT_FACE_TYPE`.
    fn kind(&self) -> u32 {
        match &self.custom {
            Some(custom) => outline_type(custom.file.data()),
            None => resolve_face(&self.family, self.axes).map_or(FONT_FACE_TRUETYPE, face_type),
        }
    }

    /// The face's index inside its font file.
    fn index(&self) -> u32 {
        match &self.custom {
            Some(custom) => custom.index,
            None => resolve_face(&self.family, self.axes).map_or(0, face_index),
        }
    }

    fn metrics(&self) -> Option<FontMetrics> {
        let font = self.font()?;
        let os2 = self.table(b"OS/2");
        Some(font_metrics_for(&font, os2.as_deref()))
    }

    /// `DWRITE_FONT_METRICS1` (48 bytes): the base metrics, the box that holds
    /// every glyph, then the sub/superscript boxes and the typographic flag,
    /// which WIE leaves at zero. A program that culls text against the glyph
    /// box (gpui) draws nothing on the edge of a clip when the box is empty.
    fn metrics1_bytes(&self) -> Option<Vec<u8>> {
        let mut bytes = self.metrics()?.to_bytes();
        let head = self.table(b"head")?;
        // `head` holds xMin, yMin, xMax, yMax from offset 36, big-endian; the
        // structure wants left, top, right, bottom.
        for at in [36, 42, 40, 38] {
            let field: [u8; 2] = head.get(at..at + 2)?.try_into().ok()?;
            bytes.extend_from_slice(&i16::from_be_bytes(field).to_le_bytes());
        }
        bytes.resize(48, 0);
        Some(bytes)
    }

    fn table(&self, tag: &[u8; 4]) -> Option<Vec<u8>> {
        match &self.custom {
            Some(custom) => sfnt_table_bytes(custom.file.data(), custom.index, tag),
            None => sfnt_table(resolve_face(&self.family, self.axes)?, tag),
        }
    }

    fn post_script_name(&self) -> Option<String> {
        match &self.custom {
            Some(custom) => custom
                .loaded()
                .map(|face| face.post_script_name.clone())
                .filter(|name| !name.is_empty()),
            None => post_script_name(resolve_face(&self.family, self.axes)?),
        }
    }

    /// `IDWriteFontFace5::Equals`.
    fn same(&self, other: &Self) -> bool {
        match (&self.custom, &other.custom) {
            (Some(a), Some(b)) => Arc::ptr_eq(&a.file, &b.file) && a.index == b.index,
            (None, None) => same_face((&self.family, self.axes), (&other.family, other.axes)),
            _ => false,
        }
    }
}

/// The formatting parameters `IDWriteTextFormat` and `IDWriteTextLayout` share.
#[derive(Debug, Clone)]
struct TextFormatRecord {
    family: String,
    locale: String,
    collection: u64,
    /// The faces of a custom `collection`, looked in before the system's.
    faces: Arc<[FontFaceRecord]>,
    /// The mappings of the `SetFontFallback` object.
    fallback: Arc<[fallback::Mapping]>,
    axes: FaceAxes,
    font_size: f32,
    text_alignment: u32,
    paragraph_alignment: u32,
    word_wrapping: u32,
    reading_direction: u32,
    flow_direction: u32,
    incremental_tab_stop: f32,
    line_spacing_method: u32,
    line_spacing: f32,
    /// Distance from the top of the line box to the baseline, in DIPs; `0.0`
    /// asks DirectWrite to derive it from the font.
    line_baseline: f32,
    underline: bool,
    strikethrough: bool,
}

impl Default for TextFormatRecord {
    fn default() -> Self {
        Self {
            family: DEFAULT_FAMILY.to_owned(),
            locale: DEFAULT_LOCALE.to_owned(),
            collection: 0,
            faces: Arc::default(),
            fallback: Arc::default(),
            axes: FaceAxes::default(),
            font_size: 12.0,
            text_alignment: TEXT_ALIGNMENT_LEADING,
            paragraph_alignment: PARAGRAPH_ALIGNMENT_NEAR,
            word_wrapping: WORD_WRAPPING_WRAP,
            reading_direction: READING_DIRECTION_LTR,
            flow_direction: FLOW_DIRECTION_TOP_TO_BOTTOM,
            incremental_tab_stop: 0.0,
            line_spacing_method: LINE_SPACING_DEFAULT,
            line_spacing: 0.0,
            line_baseline: 0.0,
            underline: false,
            strikethrough: false,
        }
    }
}

impl TextFormatRecord {
    #[cfg(test)]
    fn axes(&self) -> FaceAxes {
        self.axes
    }

    /// The face the format selects.
    fn face(&self) -> FontFaceRecord {
        self.faces
            .iter()
            .filter(|face| face.family.eq_ignore_ascii_case(&self.family))
            .min_by_key(|face| face.axes.distance(self.axes))
            .cloned()
            .unwrap_or_else(|| FontFaceRecord {
                family: self.family.clone(),
                axes: self.axes,
                custom: None,
            })
    }
}

/// The formatting of one stretch of a text layout.
#[derive(Debug, Clone)]
struct StyleSpan {
    /// One past the stretch's last UTF-16 unit; it starts where the one before
    /// it ends.
    end: usize,
    format: TextFormatRecord,
}

/// One `IDWriteTextLayout`: a format, the string, and its box.
#[derive(Debug, Clone)]
struct TextLayoutRecord {
    format: TextFormatRecord,
    /// What the ranged setters made of `format`, over the whole text; empty
    /// while every range still has it.
    spans: Vec<StyleSpan>,
    units: Vec<u16>,
    max_width: f32,
    max_height: f32,
    /// The measurement, filled on first use (`GetMetrics`, the hit tests).
    measured: Option<LaidOut>,
}

impl Default for TextLayoutRecord {
    fn default() -> Self {
        Self {
            format: TextFormatRecord::default(),
            spans: Vec::new(),
            units: Vec::new(),
            max_width: f32::INFINITY,
            max_height: f32::INFINITY,
            measured: None,
        }
    }
}

impl TextLayoutRecord {
    /// Apply `change` to the formatting of `length` units from `start`.
    fn restyle(&mut self, start: usize, length: usize, change: impl Fn(&mut TextFormatRecord)) {
        let total = self.units.len();
        let start = start.min(total);
        let end = start.saturating_add(length).min(total);
        self.invalidate();
        if start == 0 && end == total {
            change(&mut self.format);
        } else if self.spans.is_empty() {
            self.spans.push(StyleSpan {
                end: total,
                format: self.format.clone(),
            });
        }
        self.split(start);
        self.split(end);
        let mut from = 0;
        for span in &mut self.spans {
            if from >= start && span.end <= end {
                change(&mut span.format);
            }
            from = span.end;
        }
    }

    /// Make a span end at `at`.
    fn split(&mut self, at: usize) {
        let Some(index) = self.spans.iter().position(|span| at <= span.end) else {
            return;
        };
        if at != 0 && self.spans[index].end != at {
            let format = self.spans[index].format.clone();
            self.spans.insert(index, StyleSpan { end: at, format });
        }
    }

    /// The formatting of the unit at `position`.
    fn style_at(&self, position: usize) -> &TextFormatRecord {
        self.spans
            .iter()
            .find(|span| position < span.end)
            .or(self.spans.last())
            .map_or(&self.format, |span| &span.format)
    }

    /// Drop the cached measurement after a change that invalidates it.
    fn invalidate(&mut self) {
        self.measured = None;
    }

    /// The wrapped width the measurement uses: the box width, or unconstrained.
    fn wrap_width(&self) -> f32 {
        if self.max_width > 0.0 && self.max_width.is_finite() {
            self.max_width
        } else {
            f32::INFINITY
        }
    }
}

/// One `IDWriteTypography`.
#[derive(Debug, Clone, Default)]
struct TypographyRecord {
    feature_count: u32,
}

/// One `IDWriteRenderingParams`.
#[derive(Debug, Clone, Copy)]
struct RenderingParamsRecord {
    gamma: f32,
    enhanced_contrast: f32,
    grayscale_enhanced_contrast: f32,
    clear_type_level: f32,
    pixel_geometry: u32,
    rendering_mode: u32,
}

impl Default for RenderingParamsRecord {
    fn default() -> Self {
        Self {
            gamma: DEFAULT_GAMMA,
            enhanced_contrast: DEFAULT_ENHANCED_CONTRAST,
            grayscale_enhanced_contrast: DEFAULT_GRAYSCALE_ENHANCED_CONTRAST,
            clear_type_level: DEFAULT_CLEAR_TYPE_LEVEL,
            pixel_geometry: PIXEL_GEOMETRY_FLAT,
            rendering_mode: RENDERING_MODE_DEFAULT,
        }
    }
}

/// One `IDWriteGlyphRunAnalysis`: the rasterized coverage of a glyph run.
///
/// The texture exists as host bytes at creation time; `CreateAlphaTexture`
/// copies the requested sub-rect out of it, so a guest cannot observe later
/// changes to the run's arrays (DirectWrite snapshots the run too).
#[derive(Debug, Clone, Default)]
struct GlyphRunAnalysisRecord {
    /// The only `DWRITE_TEXTURE_TYPE` answered, from [`texture_type_for`]; the
    /// mismatched type sees the empty rect / `E_INVALIDARG` real DirectWrite
    /// reports.
    texture_type: u32,
    /// Texture bounds `{left, top, right, bottom}` — the integer pixel rect
    /// `coverage` spans, in the same space as the run's baseline origin
    /// (`right`/`bottom` exclusive). All zero when the run has no ink.
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    /// Row-major 1-byte-per-pixel coverage, `(right - left) * (bottom - top)`
    /// bytes.
    coverage: Vec<u8>,
}

/// One `IDWriteLocalizedStrings`.
#[derive(Debug, Clone, Default)]
struct LocalizedStringsRecord {
    strings: Vec<String>,
    locale: String,
}

impl LocalizedStringsRecord {
    /// A one-string set: the shape every name getter in this module produces.
    fn single(text: String) -> Self {
        Self {
            strings: vec![text],
            locale: DEFAULT_LOCALE.to_owned(),
        }
    }

    fn count(&self) -> u32 {
        u32::try_from(self.strings.len()).unwrap_or(u32::MAX)
    }

    fn get(&self, index: u32) -> Option<&str> {
        self.strings
            .get(usize::try_from(index).unwrap_or(usize::MAX))
            .map(String::as_str)
    }
}

/// The payload each `IDWrite*` interface WIE implements carries.
#[derive(Debug)]
enum ObjectRecord {
    Factory,
    Collection(CollectionRecord),
    Family(FamilyRecord),
    List(ListRecord),
    Font(FontFaceRecord),
    Face(FontFaceRecord),
    GdiInterop,
    TextFormat(Box<TextFormatRecord>),
    TextLayout(Box<TextLayoutRecord>),
    Typography(TypographyRecord),
    RenderingParams(RenderingParamsRecord),
    GlyphRunAnalysis(GlyphRunAnalysisRecord),
    LocalizedStrings(LocalizedStringsRecord),
    /// Opaque by design: the interface adds no method to `IUnknown`, and WIE's
    /// layout draws digits as they are written.
    NumberSubstitution,
    TextAnalyzer,
    FontSet(font_set::FontSetRecord),
    FontSetBuilder(Vec<FontFaceRecord>),
    FaceReference(FontFaceRecord),
    InMemoryLoader {
        files: u32,
    },
    FontFallback(Arc<[fallback::Mapping]>),
    FontFallbackBuilder(Vec<fallback::Mapping>),
    FontFile(font_file::FontFileRecord),
    FontFileLoader,
    FontFileStream(font_file::FileSource),
}

impl ObjectRecord {
    /// The interfaces this object answers `QueryInterface` for (besides
    /// `IUnknown`). A versioned interface (`IDWriteFactory6`) may only be
    /// listed once the object's vtable has every slot up to that version.
    fn iids(&self) -> &'static [[u8; 16]] {
        match self {
            Self::Factory => &[
                IID_IDWRITE_FACTORY,
                IID_IDWRITE_FACTORY1,
                IID_IDWRITE_FACTORY2,
                IID_IDWRITE_FACTORY3,
                IID_IDWRITE_FACTORY4,
                IID_IDWRITE_FACTORY5,
                IID_IDWRITE_FACTORY6,
            ],
            Self::Collection(_) => &[
                IID_IDWRITE_FONT_COLLECTION,
                IID_IDWRITE_FONT_COLLECTION1,
                IID_IDWRITE_FONT_COLLECTION2,
            ],
            Self::Family(_) => &[
                IID_IDWRITE_FONT_FAMILY,
                IID_IDWRITE_FONT_FAMILY1,
                IID_IDWRITE_FONT_FAMILY2,
            ],
            Self::List(_) => &[
                IID_IDWRITE_FONT_LIST,
                IID_IDWRITE_FONT_LIST1,
                IID_IDWRITE_FONT_LIST2,
            ],
            Self::Font(_) => &[IID_IDWRITE_FONT, IID_IDWRITE_FONT1, IID_IDWRITE_FONT2],
            Self::Face(_) => &[
                IID_IDWRITE_FONT_FACE,
                IID_IDWRITE_FONT_FACE1,
                IID_IDWRITE_FONT_FACE2,
                IID_IDWRITE_FONT_FACE3,
                IID_IDWRITE_FONT_FACE4,
                IID_IDWRITE_FONT_FACE5,
            ],
            Self::GdiInterop => &[IID_IDWRITE_GDI_INTEROP],
            Self::TextFormat(_) => &[IID_IDWRITE_TEXT_FORMAT, IID_IDWRITE_TEXT_FORMAT1],
            Self::TextLayout(_) => &[IID_IDWRITE_TEXT_FORMAT, IID_IDWRITE_TEXT_LAYOUT],
            Self::Typography(_) => &[IID_IDWRITE_TYPOGRAPHY],
            Self::RenderingParams(_) => &[
                IID_IDWRITE_RENDERING_PARAMS,
                IID_IDWRITE_RENDERING_PARAMS1,
                IID_IDWRITE_RENDERING_PARAMS2,
                IID_IDWRITE_RENDERING_PARAMS3,
            ],
            Self::GlyphRunAnalysis(_) => &[IID_IDWRITE_GLYPH_RUN_ANALYSIS],
            Self::LocalizedStrings(_) => &[IID_IDWRITE_LOCALIZED_STRINGS],
            Self::NumberSubstitution => &[IID_IDWRITE_NUMBER_SUBSTITUTION],
            Self::TextAnalyzer => &[text_analyzer::IID_IDWRITE_TEXT_ANALYZER],
            Self::FontSet(_) => &[font_set::IID_IDWRITE_FONT_SET],
            Self::FontSetBuilder(_) => &[
                font_set::IID_IDWRITE_FONT_SET_BUILDER,
                font_set::IID_IDWRITE_FONT_SET_BUILDER1,
            ],
            Self::FaceReference(_) => &[font_set::IID_IDWRITE_FONT_FACE_REFERENCE],
            Self::InMemoryLoader { .. } => &[
                font_file::IID_IDWRITE_FONT_FILE_LOADER,
                font_set::IID_IDWRITE_IN_MEMORY_FONT_FILE_LOADER,
            ],
            Self::FontFallback(_) => &[fallback::IID_IDWRITE_FONT_FALLBACK],
            Self::FontFallbackBuilder(_) => &[fallback::IID_IDWRITE_FONT_FALLBACK_BUILDER],
            Self::FontFile(_) => &[font_file::IID_IDWRITE_FONT_FILE],
            Self::FontFileLoader => &[
                font_file::IID_IDWRITE_FONT_FILE_LOADER,
                font_file::IID_IDWRITE_LOCAL_FONT_FILE_LOADER,
            ],
            Self::FontFileStream(_) => &[font_file::IID_IDWRITE_FONT_FILE_STREAM],
        }
    }
}

/// One live DirectWrite COM object.
#[derive(Debug)]
struct LiveObject {
    refcount: u32,
    record: ObjectRecord,
}

/// DirectWrite COM object table for `dwrite.dll`.
#[derive(Debug, Default)]
pub struct DWriteState {
    objects: HashMap<u64, LiveObject>,
    /// The `GetGlyphRunOutline` sequences in flight, keyed by the token the
    /// guest-call frame's seeds carry: a re-entry arrives with the callee's
    /// registers, so the script — which bakes the sink call addresses — has to
    /// live in host state the token can find again.
    outline_runs: HashMap<u64, OutlineRunState>,
    /// The next `outline_runs` token.
    outline_token: u64,
    /// The `IDWriteFontFile` of each system face handed out so far, by its
    /// index in the font database.
    font_files: HashMap<u32, u64>,
    /// The one `IDWriteFontFileLoader`; 0 until a guest asks for it.
    font_file_loader: u64,
    /// The guest-supplied font files still in use, by reference key.
    custom_files: HashMap<u32, Weak<custom_font::CustomFile>>,
    /// Numbers the custom reference keys.
    next_custom_file: u32,
    /// Font bytes read out of a guest stream whose call sequence is still
    /// running, by that sequence's scratch address.
    incoming_font: HashMap<u64, Vec<u8>>,
    /// Likewise, the faces a running collection enumeration has found so far.
    incoming_faces: HashMap<u64, Vec<FontFaceRecord>>,
    /// The font faces handed out through a font set or a text renderer, one
    /// object per face for the whole session: gpui knows a font by its face's
    /// address.
    shared_faces: Vec<(FontFaceRecord, u64)>,
}

impl DWriteState {
    /// Record a freshly allocated object as live with one reference.
    fn insert(&mut self, object: u64, record: ObjectRecord) {
        self.objects.insert(
            object,
            LiveObject {
                refcount: 1,
                record,
            },
        );
    }

    /// One `AddRef`; an untracked handle reports itself live rather than
    /// resurrecting a record that was already released.
    fn add_ref(&mut self, object: u64) -> u32 {
        let Some(live) = self.objects.get_mut(&object) else {
            return 1;
        };
        live.refcount = live.refcount.saturating_add(1);
        live.refcount
    }

    /// One `Release`.
    fn release(&mut self, object: u64) -> u32 {
        let Some(live) = self.objects.get_mut(&object) else {
            return 0;
        };
        live.refcount = live.refcount.saturating_sub(1);
        let left = live.refcount;
        if left == 0 {
            self.objects.remove(&object);
        }
        left
    }

    fn record(&self, object: u64) -> Option<&ObjectRecord> {
        self.objects.get(&object).map(|live| &live.record)
    }

    /// The one `[u8; 16]` this object answers `QueryInterface` with.
    fn iids(&self, object: u64) -> &'static [[u8; 16]] {
        self.record(object).map_or(&[], ObjectRecord::iids)
    }

    fn collection(&self, object: u64) -> Option<&CollectionRecord> {
        match self.record(object)? {
            ObjectRecord::Collection(record) => Some(record),
            _ => None,
        }
    }

    fn family(&self, object: u64) -> Option<&FamilyRecord> {
        match self.record(object)? {
            ObjectRecord::Family(record) => Some(record),
            _ => None,
        }
    }

    fn font(&self, object: u64) -> Option<&FontFaceRecord> {
        match self.record(object)? {
            ObjectRecord::Font(record) => Some(record),
            _ => None,
        }
    }

    fn list(&self, object: u64) -> Option<&ListRecord> {
        match self.record(object)? {
            ObjectRecord::List(record) => Some(record),
            _ => None,
        }
    }

    fn face(&self, object: u64) -> Option<&FontFaceRecord> {
        match self.record(object)? {
            ObjectRecord::Face(record) => Some(record),
            _ => None,
        }
    }

    /// The formatting parameters of a text format *or* a text layout — the
    /// slots `3..=27` are declared by both interfaces with identical
    /// signatures, so they share one accessor.
    fn text_format(&self, object: u64) -> Option<&TextFormatRecord> {
        match self.record(object)? {
            ObjectRecord::TextFormat(record) => Some(record),
            ObjectRecord::TextLayout(record) => Some(&record.format),
            _ => None,
        }
    }

    fn text_format_mut(&mut self, object: u64) -> Option<&mut TextFormatRecord> {
        match &mut self.objects.get_mut(&object)?.record {
            ObjectRecord::TextFormat(record) => Some(record),
            ObjectRecord::TextLayout(record) => Some(&mut record.format),
            _ => None,
        }
    }

    fn layout(&self, object: u64) -> Option<&TextLayoutRecord> {
        match self.record(object)? {
            ObjectRecord::TextLayout(record) => Some(record),
            _ => None,
        }
    }

    fn layout_mut(&mut self, object: u64) -> Option<&mut TextLayoutRecord> {
        match &mut self.objects.get_mut(&object)?.record {
            ObjectRecord::TextLayout(record) => Some(record),
            _ => None,
        }
    }

    fn typography(&self, object: u64) -> Option<&TypographyRecord> {
        match self.record(object)? {
            ObjectRecord::Typography(record) => Some(record),
            _ => None,
        }
    }

    fn typography_mut(&mut self, object: u64) -> Option<&mut TypographyRecord> {
        match &mut self.objects.get_mut(&object)?.record {
            ObjectRecord::Typography(record) => Some(record),
            _ => None,
        }
    }

    fn rendering_params(&self, object: u64) -> Option<RenderingParamsRecord> {
        match self.record(object)? {
            ObjectRecord::RenderingParams(record) => Some(*record),
            _ => None,
        }
    }

    fn glyph_run_analysis(&self, object: u64) -> Option<GlyphRunAnalysisRecord> {
        match self.record(object)? {
            ObjectRecord::GlyphRunAnalysis(record) => Some(record.clone()),
            _ => None,
        }
    }

    fn strings(&self, object: u64) -> Option<&LocalizedStringsRecord> {
        match self.record(object)? {
            ObjectRecord::LocalizedStrings(record) => Some(record),
            _ => None,
        }
    }
}

// ── guest-struct writers ───────────────────────────────────────────────────

/// Little-endian struct builder: DirectWrite's out-structs are plain fields.
#[derive(Debug, Default)]
struct FieldBytes(Vec<u8>);

impl FieldBytes {
    fn u32(mut self, value: u32) -> Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    fn i32(mut self, value: i32) -> Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    fn f32(mut self, value: f32) -> Self {
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    fn take(self) -> Vec<u8> {
        self.0
    }
}

// ── the glyph rasterizer `d2d1` draws text with ────────────────────────────
//
// `d2d1`'s `DrawText` / `DrawTextLayout` / `DrawGlyphRun` need pixels, not
// metrics, and they need them keyed to the same `ab_glyph` faces every metric
// above comes from — otherwise text measured here and drawn there would be two
// different fonts. The two helpers below are that seam: `glyph_mask` rasterizes
// one glyph into a coverage buffer positioned relative to the pen (the baseline
// origin), and `glyph_index_for` maps a character to the glyph a face renders
// for it. All of it is `ab_glyph`'s rasterizer, so the mask is the same outline
// `gdi32`'s GDI lane draws.

/// One rasterized glyph: its coverage mask plus the geometry a text renderer
/// needs to place it.
#[derive(Debug, Clone, Default)]
pub(crate) struct GlyphMask {
    /// Advance width in DIPs at the rasterized size.
    pub(crate) advance: f32,
    /// Left edge of the mask relative to the pen, in pixels.
    pub(crate) left: i32,
    /// Top edge of the mask relative to the baseline, in pixels (negative is
    /// above the baseline, which is where Latin caps sit).
    pub(crate) top: i32,
    /// Mask width in pixels.
    pub(crate) width: u32,
    /// Mask height in pixels.
    pub(crate) height: u32,
    /// Row-major coverage, one byte per pixel, `width * height` of them.
    pub(crate) coverage: Vec<u8>,
}

/// Rasterize glyph `glyph` of `family` at `font_size` DIPs into a coverage mask.
///
/// `None` when no face resolves on this host or the face has no such glyph; the
/// caller then draws nothing for that character rather than substituting a
/// different font behind the guest's back.
pub(crate) fn glyph_mask(
    family: &str,
    weight: u32,
    style: u32,
    stretch: u32,
    font_size: f32,
    glyph: u16,
) -> Option<GlyphMask> {
    let axes = FaceAxes {
        weight,
        style,
        stretch,
    };
    font_glyph_mask(&font_for(family, axes)?, font_size, glyph)
}

/// The mask of `glyph` in `font`; see [`glyph_mask`].
pub(crate) fn font_glyph_mask(font: &FontArc, font_size: f32, glyph: u16) -> Option<GlyphMask> {
    if !font_size.is_finite() || font_size <= 0.0 {
        return None;
    }
    let scaled = font.as_scaled(em_px_scale(font, font_size, font_size));
    let id = ab_glyph::GlyphId(glyph);
    let advance = scaled.h_advance(id);
    let positioned = scaled.outline_glyph(ab_glyph::Glyph {
        id,
        scale: scaled.scale(),
        position: ab_glyph::point(0.0, 0.0),
    });
    let Some(positioned) = positioned else {
        // A whitespace glyph has an advance and no outline: a real answer, not
        // a missing glyph.
        return Some(GlyphMask {
            advance,
            ..GlyphMask::default()
        });
    };
    let bounds = positioned.px_bounds();
    let left = bounds.min.x.floor() as i32;
    let top = bounds.min.y.floor() as i32;
    let right = bounds.max.x.ceil() as i32;
    let bottom = bounds.max.y.ceil() as i32;
    let width = u32::try_from(right.saturating_sub(left).max(0)).unwrap_or(0);
    let height = u32::try_from(bottom.saturating_sub(top).max(0)).unwrap_or(0);
    let mut coverage = vec![0_u8; (width as usize).saturating_mul(height as usize)];
    positioned.draw(|x, y, value| {
        let cx = i32::try_from(x).unwrap_or(0);
        let cy = i32::try_from(y).unwrap_or(0);
        if cx < 0 || cy < 0 || cx as u32 >= width || cy as u32 >= height {
            return;
        }
        let index = (cy as usize)
            .saturating_mul(width as usize)
            .saturating_add(cx as usize);
        if let Some(slot) = coverage.get_mut(index) {
            let alpha = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
            *slot = alpha.max(*slot);
        }
    });
    Some(GlyphMask {
        advance,
        left,
        top,
        width,
        height,
        coverage,
    })
}

/// The glyph `font`'s CMAP maps `ch` to in `family`, or the `.notdef` glyph.
pub(crate) fn glyph_index_for(
    family: &str,
    weight: u32,
    style: u32,
    stretch: u32,
    ch: char,
) -> u16 {
    let axes = FaceAxes {
        weight,
        style,
        stretch,
    };
    font_for(family, axes).map_or(NOTDEF_GLYPH, |font| font.glyph_id(ch).0)
}

/// The advance of `glyph` at `font_size` DIPs, which is what a text renderer
/// adds to the pen.
pub(crate) fn glyph_advance(
    family: &str,
    weight: u32,
    style: u32,
    stretch: u32,
    font_size: f32,
    glyph: u16,
) -> f32 {
    if !font_size.is_finite() || font_size <= 0.0 {
        return 0.0;
    }
    let axes = FaceAxes {
        weight,
        style,
        stretch,
    };
    let Some(font) = font_for(family, axes) else {
        return font_size * FALLBACK_ADVANCE_RATIO;
    };
    font.as_scaled(em_px_scale(&font, font_size, font_size))
        .h_advance(ab_glyph::GlyphId(glyph))
}

// ── glyph-run analysis (`IDWriteFactory::CreateGlyphRunAnalysis`) ──────────

/// One glyph of a guest run at its resolved pen position in analysis space.
struct AnalysisGlyph {
    id: u16,
    x: f32,
    y: f32,
}

/// The texture type an analysis produces, and the only type
/// `GetAlphaTextureBounds` / `CreateAlphaTexture` accept for it: aliased mode
/// and greyscale antialiasing rasterize one coverage byte per pixel, everything
/// else the ClearType three-channel texture.
fn texture_type_for(rendering_mode: u32, antialias_mode: u32) -> u32 {
    if rendering_mode == RENDERING_MODE_ALIASED || antialias_mode == TEXT_ANTIALIAS_MODE_GRAYSCALE {
        TEXTURE_ALIASED_1X1
    } else {
        TEXTURE_CLEARTYPE_3X1
    }
}

/// Rasterize a resolved glyph run into one shared coverage buffer.
///
/// Glyph outlines are scaled to `scale_x`/`scale_y` pixels per em (the run's
/// `fontEmSize` times the transform, times `pixelsPerDip` on the v1 overload)
/// and placed at their pen positions; the union of their integer pixel rects
/// becomes the analysis's texture bounds. A run with no ink — whitespace, an
/// empty run, or a texture past [`MAX_ANALYSIS_PIXELS`] — reports the empty
/// rect rather than a fake one.
fn analyze_glyph_run(
    font: &FontArc,
    glyphs: &[AnalysisGlyph],
    scale_x: f32,
    scale_y: f32,
    rendering_mode: u32,
) -> GlyphRunAnalysisRecord {
    let mut record = GlyphRunAnalysisRecord::default();
    if !scale_x.is_finite() || !scale_y.is_finite() || scale_x <= 0.0 || scale_y <= 0.0 {
        return record;
    }
    let (snap_x, snap_y) = pixel_snapping(rendering_mode);
    let scaled = font.as_scaled(em_px_scale(font, scale_x, scale_y));
    let mut placed: Vec<(ab_glyph::OutlinedGlyph, i32, i32)> = Vec::new();
    let (mut left, mut top, mut right, mut bottom) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for glyph in glyphs {
        let x = if snap_x { glyph.x.round() } else { glyph.x };
        let y = if snap_y { glyph.y.round() } else { glyph.y };
        let Some(positioned) = scaled.outline_glyph(ab_glyph::Glyph {
            id: ab_glyph::GlyphId(glyph.id),
            scale: scaled.scale(),
            position: ab_glyph::point(x, y),
        }) else {
            continue;
        };
        let bounds = positioned.px_bounds();
        let g_left = bounds.min.x.floor() as i32;
        let g_top = bounds.min.y.floor() as i32;
        left = left.min(g_left);
        top = top.min(g_top);
        right = right.max(bounds.max.x.ceil() as i32);
        bottom = bottom.max(bounds.max.y.ceil() as i32);
        placed.push((positioned, g_left, g_top));
    }
    if left >= right || top >= bottom {
        return record;
    }
    let width = right.saturating_sub(left);
    let height = bottom.saturating_sub(top);
    if i64::from(width) * i64::from(height) > MAX_ANALYSIS_PIXELS {
        return record;
    }
    let mut coverage = vec![0_u8; (width as usize).saturating_mul(height as usize)];
    for (positioned, g_left, g_top) in placed {
        positioned.draw(|x, y, value| {
            let px = g_left + i32::try_from(x).unwrap_or(i32::MAX) - left;
            let py = g_top + i32::try_from(y).unwrap_or(i32::MAX) - top;
            if px < 0 || py < 0 || px >= width || py >= height {
                return;
            }
            let index = (py as usize).saturating_mul(width as usize) + (px as usize);
            if let Some(slot) = coverage.get_mut(index) {
                let alpha = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
                *slot = alpha.max(*slot);
            }
        });
    }
    record.left = left;
    record.top = top;
    record.right = right;
    record.bottom = bottom;
    record.coverage = coverage;
    record
}

/// The `ab_glyph` scale for a font size given in pixels per em.
///
/// `PxScale` is not pixels per em: it is the pixel height of `ascent -
/// descent`, so passing an em size straight in drew every glyph smaller than
/// DirectWrite (and the layout, which measures per em) by `height / upem`,
/// typically 15-20 %.
fn em_px_scale(font: &FontArc, em_x: f32, em_y: f32) -> ab_glyph::PxScale {
    let upem = font
        .units_per_em()
        .filter(|upem| *upem > 0.0)
        .unwrap_or(1000.0);
    let height_per_em = font.height_unscaled() / upem;
    ab_glyph::PxScale {
        x: em_x * height_per_em,
        y: em_y * height_per_em,
    }
}

/// Which pen-position axes a `DWRITE_RENDERING_MODE` snaps to whole pixels.
///
/// Hinted DirectWrite grid-fits ALIASED (1), GDI_CLASSIC (2) and GDI_NATURAL
/// (3) on both axes and NATURAL (4) vertically only; NATURAL_SYMMETRIC,
/// OUTLINE and the DEFAULT/unknown modes keep subpixel positions. Without a
/// bytecode hinter, snapping the pen is what keeps a 1-px stem on one pixel
/// column instead of smearing it grey across two.
fn pixel_snapping(rendering_mode: u32) -> (bool, bool) {
    match rendering_mode {
        RENDERING_MODE_ALIASED | 2 | 3 => (true, true),
        4 => (false, true),
        _ => (false, false),
    }
}

/// Read one little-endian `float` from guest memory.
fn read_guest_f32(ctx: &mut HandlerContext<'_>, address: u64) -> Result<f32> {
    Ok(f32::from_bits(crate::guest_memory::read_u32(
        &mut *ctx.engine,
        address,
    )?))
}

/// The arguments one `CreateGlyphRunAnalysis` version passes through, read
/// from the caller's positional slots.
struct GlyphRunRequest {
    run_ptr: u64,
    transform_ptr: u64,
    pixels_per_dip: f32,
    rendering_mode: u32,
    antialias_mode: u32,
    origin_x: f32,
    origin_y: f32,
    out_index: usize,
}

/// `IDWriteFactory::CreateGlyphRunAnalysis` (slot 23): the v1 overload, with
/// `pixelsPerDip` and no grid-fit / antialias parameters. Its out-parameter
/// sits at argument 8, after the two stack floats.
fn factory_create_glyph_run_analysis_v1(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let run_ptr = arg(&mut *ctx.engine, 1)?;
    let transform_ptr = arg(&mut *ctx.engine, 3)?;
    let pixels_per_dip = read_f32_arg(ctx, 2)?;
    let rendering_mode = read_u32_arg(ctx, 4)?;
    let origin_x = read_f32_arg(ctx, 6)?;
    let origin_y = read_f32_arg(ctx, 7)?;
    create_glyph_run_analysis(
        ctx,
        GlyphRunRequest {
            run_ptr,
            transform_ptr,
            pixels_per_dip,
            rendering_mode,
            antialias_mode: TEXT_ANTIALIAS_MODE_CLEARTYPE,
            origin_x,
            origin_y,
            out_index: 8,
        },
    )
}

/// `IDWriteFactory2/3::CreateGlyphRunAnalysis` (slots 30, 31 — the Factory3
/// overload only widens the rendering-mode enum): no `pixelsPerDip`, out at
/// argument 9.
fn factory_create_glyph_run_analysis_v2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let run_ptr = arg(&mut *ctx.engine, 1)?;
    let transform_ptr = arg(&mut *ctx.engine, 2)?;
    let rendering_mode = read_u32_arg(ctx, 3)?;
    let antialias_mode = read_u32_arg(ctx, 6)?;
    let origin_x = read_f32_arg(ctx, 7)?;
    let origin_y = read_f32_arg(ctx, 8)?;
    create_glyph_run_analysis(
        ctx,
        GlyphRunRequest {
            run_ptr,
            transform_ptr,
            pixels_per_dip: 1.0,
            rendering_mode,
            antialias_mode,
            origin_x,
            origin_y,
            out_index: 9,
        },
    )
}

/// Build the analysis record for one `CreateGlyphRunAnalysis` call.
///
/// `run_ptr` points at the guest's `DWRITE_GLYPH_RUN` (`fontFace`, `fontEmSize`
/// at +8, `glyphCount` at +12, `glyphIndices` at +16, `glyphAdvances` at +24,
/// `glyphOffsets` at +32); `transform_ptr` at a `DWRITE_MATRIX`, or 0 for
/// identity. Glyphs are placed at `origin` + the transform's translation +
/// cumulative advances + the run's own offsets; the transform's 2×2 part scales
/// the outlines. The transform's skew terms (and any rotation a guest could
/// smuggle through them) are ignored — WIE's guests scale and translate only.
fn create_glyph_run_analysis(
    ctx: &mut HandlerContext<'_>,
    request: GlyphRunRequest,
) -> Result<WinApiHandlerResult> {
    let GlyphRunRequest {
        run_ptr,
        transform_ptr,
        pixels_per_dip,
        rendering_mode,
        antialias_mode,
        origin_x,
        origin_y,
        out_index,
    } = request;
    let mut record = if run_ptr == 0 {
        GlyphRunAnalysisRecord::default()
    } else {
        let font_face = crate::guest_memory::read_u64(&mut *ctx.engine, run_ptr)?;
        let Some(face) = ctx.state.dwrite().face(font_face).cloned() else {
            return ctx.finish(E_INVALIDARG);
        };
        let Some(font) = face.font() else {
            return ctx.finish(E_FAIL);
        };
        let (mut m11, mut m22, mut dx, mut dy) = (1.0_f32, 1.0_f32, 0.0_f32, 0.0_f32);
        if transform_ptr != 0 {
            m11 = read_guest_f32(ctx, transform_ptr)?;
            // +4 and +8 are m12/m21, the skew terms (see above).
            m22 = read_guest_f32(ctx, transform_ptr.saturating_add(12))?;
            dx = read_guest_f32(ctx, transform_ptr.saturating_add(16))?;
            dy = read_guest_f32(ctx, transform_ptr.saturating_add(20))?;
        }
        let em_size = read_guest_f32(ctx, run_ptr.saturating_add(8))?;
        let glyph_count =
            crate::guest_memory::read_u32(&mut *ctx.engine, run_ptr.saturating_add(12))?;
        if usize::try_from(glyph_count).unwrap_or(usize::MAX) > MAX_RUN_GLYPHS {
            return ctx.finish(E_INVALIDARG);
        }
        let indices_ptr =
            crate::guest_memory::read_u64(&mut *ctx.engine, run_ptr.saturating_add(16))?;
        let advances_ptr =
            crate::guest_memory::read_u64(&mut *ctx.engine, run_ptr.saturating_add(24))?;
        let offsets_ptr =
            crate::guest_memory::read_u64(&mut *ctx.engine, run_ptr.saturating_add(32))?;
        let mut glyphs = Vec::new();
        let mut cumulative = 0.0_f32;
        for index in 0..glyph_count {
            let slot = u64::from(index);
            let (advance_offset, ascender_offset) = if offsets_ptr != 0 {
                let at = offsets_ptr.saturating_add(slot.saturating_mul(8));
                (
                    read_guest_f32(ctx, at)?,
                    read_guest_f32(ctx, at.saturating_add(4))?,
                )
            } else {
                (0.0_f32, 0.0_f32)
            };
            let id = if indices_ptr != 0 {
                crate::guest_memory::read_u16(
                    &mut *ctx.engine,
                    indices_ptr.saturating_add(slot.saturating_mul(2)),
                )?
            } else {
                NOTDEF_GLYPH
            };
            // `ascenderOffset` is positive above the baseline; analysis space
            // is y-down, like the texture rect.
            glyphs.push(AnalysisGlyph {
                id,
                x: origin_x + dx + cumulative + advance_offset,
                y: origin_y + dy - ascender_offset,
            });
            if advances_ptr != 0 {
                cumulative +=
                    read_guest_f32(ctx, advances_ptr.saturating_add(slot.saturating_mul(4)))?;
            }
        }
        analyze_glyph_run(
            &font,
            &glyphs,
            em_size * m11 * pixels_per_dip,
            em_size * m22 * pixels_per_dip,
            rendering_mode,
        )
    };
    record.texture_type = texture_type_for(rendering_mode, antialias_mode);
    finish_object(
        ctx,
        out_index,
        HostComIface::DWriteGlyphRunAnalysis,
        GLYPH_RUN_ANALYSIS_SLOTS,
        ObjectRecord::GlyphRunAnalysis(record),
    )
}

/// `IDWriteGlyphRunAnalysis::CreateAlphaTexture`: copy the requested rect of
/// the analysis's coverage into the guest buffer, ClearType-style (one
/// coverage byte replicated to R, G, B) or aliased (one byte per pixel).
fn create_alpha_texture(
    ctx: &mut HandlerContext<'_>,
    analysis: &GlyphRunAnalysisRecord,
    rect_index: usize,
    buffer_index: usize,
    size_index: usize,
) -> Result<WinApiHandlerResult> {
    let bounds_ptr = arg(&mut *ctx.engine, rect_index)?;
    let alpha_out = arg(&mut *ctx.engine, buffer_index)?;
    let buffer_size = read_u32_arg(ctx, size_index)?;
    if bounds_ptr == 0 || alpha_out == 0 {
        return ctx.finish(E_POINTER);
    }
    let left = crate::guest_memory::read_i32(&mut *ctx.engine, bounds_ptr)?;
    let top = crate::guest_memory::read_i32(&mut *ctx.engine, bounds_ptr.saturating_add(4))?;
    let right = crate::guest_memory::read_i32(&mut *ctx.engine, bounds_ptr.saturating_add(8))?;
    let bottom = crate::guest_memory::read_i32(&mut *ctx.engine, bounds_ptr.saturating_add(12))?;
    if right <= left || bottom <= top {
        return ctx.finish(E_INVALIDARG);
    }
    let width = right - left;
    let height = bottom - top;
    let channels: i64 = if analysis.texture_type == TEXTURE_ALIASED_1X1 {
        1
    } else {
        3
    };
    let required = i64::from(width) * i64::from(height) * channels;
    if required > i64::from(buffer_size) {
        return ctx.finish(E_NOT_SUFFICIENT_BUFFER);
    }
    let mut bytes = Vec::with_capacity(required as usize);
    for y in top..bottom {
        for x in left..right {
            let value = analysis_coverage_at(analysis, x, y);
            bytes.extend(std::iter::repeat_n(value, channels as usize));
        }
    }
    write_bytes(&mut *ctx.engine, alpha_out, &bytes)?;
    ctx.finish(S_OK)
}

/// One pixel of the analysis's coverage, 0 where the requested rect reaches
/// past the texture — Qt pads its rect with a glyph margin.
fn analysis_coverage_at(analysis: &GlyphRunAnalysisRecord, x: i32, y: i32) -> u8 {
    let width = analysis.right.saturating_sub(analysis.left);
    if width <= 0
        || x < analysis.left
        || x >= analysis.right
        || y < analysis.top
        || y >= analysis.bottom
    {
        return 0;
    }
    let index = ((y - analysis.top) as usize).saturating_mul(width as usize)
        + ((x - analysis.left) as usize);
    analysis.coverage.get(index).copied().unwrap_or(0)
}

/// `IDWriteFontFace::TryGetFontTable`: the raw sfnt table bytes of the face's
/// font file, copied into freshly allocated coherent guest memory.
///
/// The tag DWORD packs its four ASCII bytes little-endian
/// (`DWRITE_MAKE_OPENTYPE_TAG('O','S','/','2')` is `0x322F534F`), so
/// `to_le_bytes` spells the sfnt directory's tag. No cache: Qt releases the
/// table context right after reading it, and the heap's coherent free lists
/// recycle a block faster than a cache keyed on `(face, tag)` would pay off.
fn try_get_font_table(
    ctx: &mut HandlerContext<'_>,
    face: &FontFaceRecord,
) -> Result<WinApiHandlerResult> {
    let tag = read_u32_arg(ctx, 1)?;
    let data_out = arg(&mut *ctx.engine, 2)?;
    let size_out = arg(&mut *ctx.engine, 3)?;
    let context_out = arg(&mut *ctx.engine, 4)?;
    let exists_out = arg(&mut *ctx.engine, 5)?;
    if data_out == 0 || size_out == 0 || context_out == 0 || exists_out == 0 {
        return ctx.finish(E_POINTER);
    }
    for out in [data_out, context_out] {
        write_u64(&mut *ctx.engine, out, 0)?;
    }
    for out in [size_out, exists_out] {
        write_u32(&mut *ctx.engine, out, 0)?;
    }
    let tag_bytes = tag.to_le_bytes();
    let Some(table) = face.table(&tag_bytes) else {
        // No such table: the honest answer is "exists = FALSE".
        return ctx.finish(S_OK);
    };
    let size = u64::try_from(table.len()).unwrap_or(0);
    let address = ctx
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(ctx.engine, size.max(1));
    if address == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_bytes(&mut *ctx.engine, address, &table)?;
    write_u64(&mut *ctx.engine, data_out, address)?;
    write_u64(&mut *ctx.engine, context_out, address)?;
    write_u32(&mut *ctx.engine, size_out, size as u32)?;
    write_u32(&mut *ctx.engine, exists_out, 1)?;
    ctx.finish(S_OK)
}

/// `IDWriteFontFace::ReleaseFontTable`: free the coherent block a
/// `TryGetFontTable` handed out.
fn release_font_table(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let context = arg(&mut *ctx.engine, 1)?;
    if context != 0 {
        ctx.heap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .free_coherent(ctx.engine, context);
    }
    ctx.finish(S_OK)
}

// ── GetGlyphRunOutline ─────────────────────────────────────────────────────

/// The guest `IDWriteGeometrySink` — the same vtable as
/// `ID2D1SimplifiedGeometrySink`: slots 0-2 are `IUnknown`, then
/// `SetFillMode`, `SetSegmentFlags`, `BeginFigure`, `AddLines`, `AddBeziers`,
/// `EndFigure`, `Close`.
mod sink_slot {
    pub(super) const SET_FILL_MODE: u64 = 3;
    pub(super) const BEGIN_FIGURE: u64 = 5;
    pub(super) const ADD_LINES: u64 = 6;
    pub(super) const ADD_BEZIERS: u64 = 7;
    pub(super) const END_FIGURE: u64 = 8;
}

/// `D2D1_FILL_MODE_WINDING` — what real DirectWrite passes to the sink.
const FILL_MODE_WINDING: u64 = 1;
/// `D2D1_FIGURE_END_CLOSED`.
const FIGURE_END_CLOSED: u64 = 1;

/// Scratch offset holding the sink pointer for the outline sequence.
const OUTLINE_SINK: u64 = 0x00;

/// A glyph run this handler still refuses to trace, beyond anything a text
/// layout produces: the per-glyph loop and the script both scale with it.
const MAX_OUTLINE_GLYPHS: u32 = 1 << 16;

/// One `GetGlyphRunOutline` sequence in flight.
#[derive(Debug, Clone)]
struct OutlineRunState {
    /// The sink-call script, replayed verbatim on every re-entry.
    script: Vec<Step>,
    /// The coherent guest block every point and bezier array lives in, freed
    /// when the sequence finishes.
    allocation: u64,
}

/// One command of a traced glyph outline, in y-down DIPs relative to the
/// baseline origin.
///
/// `Lines` and `Beziers` are the batches one `AddLines`/`AddBeziers` call
/// consumes: consecutive same-kind curves of a contour merge into one.
#[derive(Debug, Clone, PartialEq)]
enum OutlineCmd {
    Begin([f32; 2]),
    Lines(Vec<[f32; 2]>),
    Beziers(Vec<[[f32; 2]; 3]>),
    End,
}

/// The outline of one glyph as sink commands.
///
/// `scale` is DIPs per design unit (`emSize / units_per_em`); `pen` is the
/// baseline origin the points are offset by. `ab_glyph` reports curves in
/// y-up design units, so `y` is flipped, and a curve that starts away from
/// the previous curve's end starts a new figure.
fn glyph_outline_cmds(font: &FontArc, glyph: u16, scale: f32, pen: [f32; 2]) -> Vec<OutlineCmd> {
    let Some(outline) = font.outline(ab_glyph::GlyphId(glyph)) else {
        return Vec::new();
    };
    let to_dips = |point: ab_glyph::Point| [pen[0] + point.x * scale, pen[1] - point.y * scale];
    let mut cmds: Vec<OutlineCmd> = Vec::new();
    let mut open = false;
    // The end of the previous curve, to detect a contour break.
    let mut last = [0.0_f32; 2];
    for curve in &outline.curves {
        let (from, cmd) = match *curve {
            ab_glyph::OutlineCurve::Line(p1, p2) => (to_dips(p1), OutlinePoint::Line(to_dips(p2))),
            ab_glyph::OutlineCurve::Quad(p1, ctrl, to) => (
                to_dips(p1),
                OutlinePoint::Bezier(quadratic_to_cubic(
                    &to_dips(p1),
                    &to_dips(ctrl),
                    &to_dips(to),
                )),
            ),
            ab_glyph::OutlineCurve::Cubic(p1, ctrl1, ctrl2, to) => (
                to_dips(p1),
                OutlinePoint::Bezier([to_dips(ctrl1), to_dips(ctrl2), to_dips(to)]),
            ),
        };
        if open && from != last {
            cmds.push(OutlineCmd::End);
            open = false;
        }
        if !open {
            cmds.push(OutlineCmd::Begin(from));
            open = true;
        }
        match cmd {
            OutlinePoint::Line(to) => match cmds.last_mut() {
                Some(OutlineCmd::Lines(points)) => points.push(to),
                _ => cmds.push(OutlineCmd::Lines(vec![to])),
            },
            OutlinePoint::Bezier([c1, c2, to]) => match cmds.last_mut() {
                Some(OutlineCmd::Beziers(segments)) => segments.push([c1, c2, to]),
                _ => cmds.push(OutlineCmd::Beziers(vec![[c1, c2, to]])),
            },
        }
        last = match cmd {
            OutlinePoint::Line(to) => to,
            OutlinePoint::Bezier([_c1, _c2, to]) => to,
        };
    }
    if open {
        cmds.push(OutlineCmd::End);
    }
    cmds
}

/// One curve's contribution to a figure: a line endpoint, or the three points
/// of a cubic segment (two controls, then the end).
enum OutlinePoint {
    Line([f32; 2]),
    Bezier([[f32; 2]; 3]),
}

/// A quadratic bezier's cubic form: the controls sit two thirds of the way
/// from each endpoint toward the shared quadratic control.
fn quadratic_to_cubic(from: &[f32; 2], ctrl: &[f32; 2], to: &[f32; 2]) -> [[f32; 2]; 3] {
    let lerp = |a: f32, b: f32| a + (b - a) * (2.0 / 3.0);
    [
        [lerp(from[0], ctrl[0]), lerp(from[1], ctrl[1])],
        [lerp(to[0], ctrl[0]), lerp(to[1], ctrl[1])],
        *to,
    ]
}

/// `D2D1_POINT_2F` packed the way Win64 passes an 8-byte struct by value: the
/// two f32 bit patterns in one register, `x` in the low dword.
fn pack_point(point: [f32; 2]) -> u64 {
    u64::from(point[0].to_bits()) | (u64::from(point[1].to_bits()) << 32)
}

/// One sink call, with array addresses still relative to the run's allocation.
#[derive(Debug, Clone, Copy)]
enum SinkCall {
    SetFillMode,
    BeginFigure([f32; 2]),
    AddLines { at: u64, count: u32 },
    AddBeziers { at: u64, count: u32 },
    EndFigure,
}

/// `IDWriteFontFace::GetGlyphRunOutline(emSize, glyphIndices, glyphAdvances,
/// glyphOffsets, glyphCount, isSideways, isRtl, geometrySink)`.
///
/// The sink is a guest COM object (Qt's own class), so tracing a run means
/// calling back into guest code: the contours are computed here into one
/// coherent guest block, and [`guest_call`] drives a `SetFillMode` /
/// per-figure `BeginFigure` / `AddLines` / `AddBeziers` / `EndFigure` script
/// against it. The sink's void methods cannot fail, so no call is checked,
/// and `Close` is the caller's (`Qt`'s sink `E_NOTIMPL`s it anyway).
///
/// A NULL `glyphAdvances` falls back to the face's own advances scaled to
/// `emSize`; a non-NULL one is used as-is, zeros included — Qt's
/// `addGlyphsToPath` passes zero advances and positions through
/// `glyphOffsets`. Sideways runs are traced upright: WIE lays text out
/// horizontally only, and the rotation a vertical run would need has no
/// caller here.
fn font_face_get_glyph_run_outline(
    ctx: &mut HandlerContext<'_>,
    face: &FontFaceRecord,
) -> Result<WinApiHandlerResult> {
    if let Some(frame) = guest_call::in_flight(ctx)? {
        // The argument registers belong to the guest callee; the script and
        // its allocation hang off the token the seeds carry.
        let token = frame.seeds[0];
        let Some(run) = ctx.state.dwrite().outline_runs.get(&token) else {
            return ctx.finish(E_FAIL);
        };
        let script = run.script.clone();
        let allocation = run.allocation;
        let failed = match guest_call::drive(ctx, &script)? {
            Outcome::Pending(result) => return Ok(result),
            Outcome::Done { failed } => failed,
        };
        return finish_outline_run(ctx, token, allocation, failed.unwrap_or(S_OK));
    }
    let em_size = read_f32_arg(ctx, 1)?;
    let indices_ptr = arg(&mut *ctx.engine, 2)?;
    let advances_ptr = arg(&mut *ctx.engine, 3)?;
    let offsets_ptr = arg(&mut *ctx.engine, 4)?;
    let glyph_count = read_u32_arg(ctx, 5)?;
    let is_rtl = read_u32_arg(ctx, 7)? != 0;
    let sink = arg(&mut *ctx.engine, 8)?;
    if sink == 0 {
        return ctx.finish(E_POINTER);
    }
    if glyph_count == 0 {
        return ctx.finish(S_OK);
    }
    if indices_ptr == 0
        || glyph_count > MAX_OUTLINE_GLYPHS
        || em_size <= 0.0
        || !em_size.is_finite()
    {
        return ctx.finish(E_INVALIDARG);
    }
    let Some(font) = face.font() else {
        return ctx.finish(E_FAIL);
    };
    let upem = font
        .units_per_em()
        .filter(|upem| *upem > 0.0)
        .unwrap_or(1000.0);
    let scale = em_size / upem;
    let count = usize::try_from(glyph_count).unwrap_or(0);

    // Trace every glyph at its pen position: the run advances by each glyph's
    // advance (the face's own when the caller passes none), and a glyph sits
    // at the pen plus its offset — mirrored for a right-to-left run, where
    // the pen moves left and the glyph hangs off the pen's left side.
    let mut cmds: Vec<OutlineCmd> = Vec::new();
    let mut pen_x = 0.0_f32;
    for index in 0..count {
        let at = u64::try_from(index).unwrap_or(u64::MAX);
        let glyph =
            crate::guest_memory::read_u16(&mut *ctx.engine, indices_ptr.saturating_add(at * 2))?;
        let advance = if advances_ptr == 0 {
            font.h_advance_unscaled(ab_glyph::GlyphId(glyph)) * scale
        } else {
            // A non-finite advance would poison the pen for the rest of the run.
            let raw = read_guest_f32(ctx, advances_ptr.saturating_add(at * 4))?;
            if raw.is_finite() { raw } else { 0.0 }
        };
        let (advance_offset, ascender_offset) = if offsets_ptr == 0 {
            (0.0_f32, 0.0_f32)
        } else {
            (
                read_guest_f32(ctx, offsets_ptr.saturating_add(at * 8))?,
                read_guest_f32(ctx, offsets_ptr.saturating_add(at * 8 + 4))?,
            )
        };
        let origin_x = if is_rtl {
            pen_x - advance - advance_offset
        } else {
            pen_x + advance_offset
        };
        cmds.extend(glyph_outline_cmds(
            &font,
            glyph,
            scale,
            [origin_x, -ascender_offset],
        ));
        pen_x = if is_rtl {
            pen_x - advance
        } else {
            pen_x + advance
        };
    }

    // Pack every point and bezier array of the whole run into one coherent
    // guest block — the arrays the sink calls point at must stay alive across
    // the re-entries, and one block frees as one.
    let mut blob: Vec<u8> = Vec::new();
    let mut calls: Vec<SinkCall> = vec![SinkCall::SetFillMode];
    for cmd in &cmds {
        match *cmd {
            OutlineCmd::Begin(start) => calls.push(SinkCall::BeginFigure(start)),
            OutlineCmd::End => calls.push(SinkCall::EndFigure),
            OutlineCmd::Lines(ref points) => {
                let at = u64::try_from(blob.len()).unwrap_or(u64::MAX);
                for point in points {
                    blob.extend_from_slice(&pack_point(*point).to_le_bytes());
                }
                calls.push(SinkCall::AddLines {
                    at,
                    count: points.len() as u32,
                });
            }
            OutlineCmd::Beziers(ref segments) => {
                let at = u64::try_from(blob.len()).unwrap_or(u64::MAX);
                for segment in segments {
                    for point in segment {
                        blob.extend_from_slice(&pack_point(*point).to_le_bytes());
                    }
                }
                calls.push(SinkCall::AddBeziers {
                    at,
                    count: segments.len() as u32,
                });
            }
        }
    }
    let size = u64::try_from(blob.len()).unwrap_or(0);
    let allocation = ctx
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(ctx.engine, size.max(1));
    if allocation == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    if !blob.is_empty() {
        write_bytes(&mut *ctx.engine, allocation, &blob)?;
    }
    let script: Vec<Step> = calls
        .iter()
        .map(|call| match *call {
            SinkCall::SetFillMode => Step::Call {
                object: OUTLINE_SINK,
                slot: sink_slot::SET_FILL_MODE,
                args: [
                    Arg::Scratch(OUTLINE_SINK),
                    Arg::Value(FILL_MODE_WINDING),
                    Arg::Value(0),
                    Arg::Value(0),
                ],
                check: Check::Ignore,
            },
            SinkCall::BeginFigure(start) => Step::Call {
                object: OUTLINE_SINK,
                slot: sink_slot::BEGIN_FIGURE,
                args: [
                    Arg::Scratch(OUTLINE_SINK),
                    Arg::Value(pack_point(start)),
                    Arg::Value(0),
                    Arg::Value(0),
                ],
                check: Check::Ignore,
            },
            SinkCall::AddLines { at, count } => Step::Call {
                object: OUTLINE_SINK,
                slot: sink_slot::ADD_LINES,
                args: [
                    Arg::Scratch(OUTLINE_SINK),
                    Arg::Value(allocation.saturating_add(at)),
                    Arg::Value(u64::from(count)),
                    Arg::Value(0),
                ],
                check: Check::Ignore,
            },
            SinkCall::AddBeziers { at, count } => Step::Call {
                object: OUTLINE_SINK,
                slot: sink_slot::ADD_BEZIERS,
                args: [
                    Arg::Scratch(OUTLINE_SINK),
                    Arg::Value(allocation.saturating_add(at)),
                    Arg::Value(u64::from(count)),
                    Arg::Value(0),
                ],
                check: Check::Ignore,
            },
            SinkCall::EndFigure => Step::Call {
                object: OUTLINE_SINK,
                slot: sink_slot::END_FIGURE,
                args: [
                    Arg::Scratch(OUTLINE_SINK),
                    Arg::Value(FIGURE_END_CLOSED),
                    Arg::Value(0),
                    Arg::Value(0),
                ],
                check: Check::Ignore,
            },
        })
        .collect();
    let token = {
        let dwrite = ctx.state.dwrite();
        dwrite.outline_token = dwrite.outline_token.wrapping_add(1);
        dwrite.outline_token
    };
    ctx.state.dwrite().outline_runs.insert(
        token,
        OutlineRunState {
            script: script.clone(),
            allocation,
        },
    );
    let frame = guest_call::open(ctx, [token, 0, 0, 0])?;
    write_u64(&mut *ctx.engine, frame.scratch + OUTLINE_SINK, sink)?;
    let failed = match guest_call::drive(ctx, &script)? {
        Outcome::Pending(result) => return Ok(result),
        Outcome::Done { failed } => failed,
    };
    finish_outline_run(ctx, token, allocation, failed.unwrap_or(S_OK))
}

/// Free the run's guest allocation and report `code` to the caller.
fn finish_outline_run(
    ctx: &mut HandlerContext<'_>,
    token: u64,
    allocation: u64,
    code: u64,
) -> Result<WinApiHandlerResult> {
    ctx.state.dwrite().outline_runs.remove(&token);
    ctx.heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .free_coherent(ctx.engine, allocation);
    ctx.finish(code)
}
///
/// `face_index` selects the offset in a `.ttc` collection; the table directory
/// is parsed by hand from the file `fontdb` has mapped.
fn sfnt_table(id: fontdb::ID, tag: &[u8; 4]) -> Option<Vec<u8>> {
    font_db()
        .with_face_data(id, |data, index| sfnt_table_bytes(data, index, tag))
        .flatten()
}

/// The bytes of the table `tag` names in the sfnt directory at face `index`
/// of a font file, or `None` when the file has no such table.
fn sfnt_table_bytes(data: &[u8], index: u32, tag: &[u8; 4]) -> Option<Vec<u8>> {
    let base = if data.get(0..4) == Some(b"ttcf") {
        let count = u32::from_be_bytes(data.get(8..12)?.try_into().ok()?) as usize;
        let index = usize::try_from(index).unwrap_or(usize::MAX);
        if index >= count {
            return None;
        }
        let at = 12usize.saturating_add(index.saturating_mul(4));
        u32::from_be_bytes(data.get(at..at.saturating_add(4))?.try_into().ok()?) as usize
    } else {
        // A plain file serves one face; a nonzero index names nothing.
        if index != 0 {
            return None;
        }
        0
    };
    let table_count = u16::from_be_bytes(
        data.get(base.saturating_add(4)..base.saturating_add(6))?
            .try_into()
            .ok()?,
    ) as usize;
    for record in 0..table_count {
        let at = base
            .saturating_add(12)
            .saturating_add(record.saturating_mul(16));
        if data.get(at..at.saturating_add(4))? == tag {
            let offset = u32::from_be_bytes(
                data.get(at.saturating_add(8)..at.saturating_add(12))?
                    .try_into()
                    .ok()?,
            ) as usize;
            let length = u32::from_be_bytes(
                data.get(at.saturating_add(12)..at.saturating_add(16))?
                    .try_into()
                    .ok()?,
            ) as usize;
            // From the start of the file, also in a collection.
            return data
                .get(offset..offset.saturating_add(length))
                .map(<[u8]>::to_vec);
        }
    }
    None
}

/// The `DWRITE_GLYPH_METRICS` rows for the guest's glyph-index array.
fn glyph_metrics_rows(
    ctx: &mut HandlerContext<'_>,
    font: &FontArc,
    indices_ptr: u64,
    count: usize,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(count.saturating_mul(28));
    for slot_index in 0..count {
        let address = indices_ptr.saturating_add(u64::try_from(slot_index).unwrap_or(0) * 2);
        let glyph = crate::guest_memory::read_u16(&mut *ctx.engine, address)?;
        out.extend_from_slice(&glyph_metrics_for(font, glyph));
    }
    Ok(out)
}

/// GDI-compatible metrics: each row's `advanceWidth` (offset 4 of the 28-byte
/// `DWRITE_GLYPH_METRICS`) becomes the design-unit value of the advance
/// rounded to whole pixels at `ppem`, which is what GDI-compatible layout
/// promises. Unrounded advances put fractional gaps between glyphs that the
/// pixel-snapped rasterizer then turns into visibly uneven spacing.
fn round_advances_to_pixels(rows: &mut [u8], units_per_em: f32, ppem: f32) {
    if !(units_per_em > 0.0 && ppem.is_finite() && ppem > 0.0) {
        return;
    }
    for row in rows.chunks_exact_mut(28) {
        let Some(field) = row.get_mut(4..8) else {
            continue;
        };
        let mut bytes = [0_u8; 4];
        bytes.copy_from_slice(field);
        let design = u32::from_le_bytes(bytes) as f32;
        let pixels = (design * ppem / units_per_em).round();
        let rounded = (pixels * units_per_em / ppem).round().max(0.0) as u32;
        field.copy_from_slice(&rounded.to_le_bytes());
    }
}

/// The first three arguments of the `GetGdiCompatible*` methods, `(emSize,
/// pixelsPerDip, transform)`, as device pixels per em.
fn pixels_per_em(ctx: &mut HandlerContext<'_>) -> Result<f32> {
    let em_size = read_f32_arg(ctx, 1)?;
    let pixels_per_dip = read_f32_arg(ctx, 2)?;
    let transform_ptr = arg(&mut *ctx.engine, 3)?;
    let m11 = if transform_ptr == 0 {
        1.0
    } else {
        read_guest_f32(ctx, transform_ptr)?
    };
    Ok(em_size * pixels_per_dip * m11.abs())
}

/// `IDWriteFontFace1`'s advances, for `(glyphCount, glyphIndices,
/// glyphAdvances)` from argument `first` on: in design units, and whole pixels
/// at `ppem` if that is given.
///
/// shortcut: `isSideways` is ignored; read `vmtx` when vertical text needs it.
fn glyph_advances(
    ctx: &mut HandlerContext<'_>,
    face: &FontFaceRecord,
    first: usize,
    ppem: Option<f32>,
) -> Result<WinApiHandlerResult> {
    let count = usize::try_from(read_u32_arg(ctx, first)?).unwrap_or(0);
    let indices_ptr = arg(&mut *ctx.engine, first + 1)?;
    let advances_ptr = arg(&mut *ctx.engine, first + 2)?;
    if indices_ptr == 0 || advances_ptr == 0 {
        return ctx.finish(E_POINTER);
    }
    let Some(font) = face.font() else {
        return ctx.finish(E_FAIL);
    };
    let mut rows = glyph_metrics_rows(ctx, &font, indices_ptr, count)?;
    if let Some(ppem) = ppem {
        round_advances_to_pixels(&mut rows, font.units_per_em().unwrap_or(1000.0), ppem);
    }
    let advances: Vec<u8> = rows
        .chunks_exact(28)
        .filter_map(|row| row.get(4..8))
        .flatten()
        .copied()
        .collect();
    write_bytes(&mut *ctx.engine, advances_ptr, &advances)?;
    ctx.finish(S_OK)
}

/// Build a `IDWriteTextFormat`-shaped object directly, for `d2d1`'s text tests.
///
/// The DirectWrite factory path needs a guest string, a collection and the whole
/// vtable; a test that only needs a format to draw with asks for one here. A host
/// with no resolvable font answers `None`, which is what a caller drawing text on
/// such a host has to cope with anyway.
#[cfg(test)]
pub(crate) fn create_text_format_for_test(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    family: &str,
    font_size: f32,
) -> Option<u64> {
    let format = TextFormatRecord {
        family: family.to_owned(),
        font_size,
        ..TextFormatRecord::default()
    };
    font_for(&format.family, format.axes())?;
    let address = alloc_host_com_object(
        engine,
        state,
        HostComIface::DWriteTextFormat,
        TEXT_FORMAT_SLOTS,
    )
    .ok()?;
    if address == 0 {
        return None;
    }
    state
        .dwrite()
        .insert(address, ObjectRecord::TextFormat(Box::new(format)));
    Some(address)
}

/// The formatting a text format or text layout object exposes to a renderer.
#[derive(Debug, Clone)]
pub(crate) struct TextFormatSnapshot {
    pub(crate) family: String,
    pub(crate) weight: u32,
    pub(crate) style: u32,
    pub(crate) stretch: u32,
    pub(crate) font_size: f32,
    pub(crate) text_alignment: u32,
    pub(crate) paragraph_alignment: u32,
}

impl TextFormatSnapshot {
    fn of(record: &TextFormatRecord) -> Self {
        Self {
            family: record.family.clone(),
            weight: record.axes.weight,
            style: record.axes.style,
            stretch: record.axes.stretch,
            font_size: record.font_size,
            text_alignment: record.text_alignment,
            paragraph_alignment: record.paragraph_alignment,
        }
    }
}

/// One laid-out line's baseline offset from the layout box's top, and its
/// left edge, for a renderer that draws a text layout.
#[derive(Debug, Clone)]
pub(crate) struct TextLayoutSnapshot {
    pub(crate) format: TextFormatSnapshot,
    /// Baseline of each line, relative to the box's top.
    pub(crate) baselines: Vec<f32>,
    /// The text of each line, as the units it was laid out from.
    pub(crate) lines: Vec<String>,
}

impl DWriteState {
    /// The format parameters of the text format object at `address`.
    pub(crate) fn d2d_text_format(&self, address: u64) -> Option<TextFormatSnapshot> {
        match self.record(address)? {
            ObjectRecord::TextFormat(record) => Some(TextFormatSnapshot::of(record)),
            _ => None,
        }
    }

    /// The format parameters of a text layout object and its wrapped lines.
    pub(crate) fn d2d_face_font(&self, address: u64) -> Option<FontArc> {
        self.face(address)?.font()
    }

    pub(crate) fn d2d_text_layout(&self, address: u64) -> Option<TextLayoutSnapshot> {
        let ObjectRecord::TextLayout(record) = self.record(address)? else {
            return None;
        };
        // The measured layout is computed once and cached, because `GetMetrics`
        // and a renderer both ask for it.
        let measured = match record.measured.clone() {
            Some(measured) => measured,
            None => measure(
                &record.units,
                &record.format,
                &record.spans,
                record.max_width,
            ),
        };
        let line_height = measured.line_height.max(0.0);
        let mut baselines = Vec::with_capacity(measured.lines.len());
        let mut lines = Vec::with_capacity(measured.lines.len());
        for (index, line) in measured.lines.iter().enumerate() {
            // Every line is one line-height tall, so line `n`'s baseline is
            // `n * lineHeight + ascent` — the same arithmetic `GetMetrics`
            // reports, which is what keeps the drawn text on its measured box.
            baselines.push(index as f32 * line_height + measured.ascent);
            let units = record.units.get(line.start..line.end).unwrap_or(&[]);
            lines.push(String::from_utf16_lossy(units));
        }
        Some(TextLayoutSnapshot {
            format: TextFormatSnapshot::of(&record.format),
            baselines,
            lines,
        })
    }
}

// ── dispatch ───────────────────────────────────────────────────────────────

crate::soft_dispatch::soft_exports! {
    ("dwritecreatefactory", handle_dwrite_create_factory),
}

/// Dispatch a `DWRITE.dll` export or COM vtable slot.
pub fn dispatch_dwrite(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some((prefix, slot)) = parse_com_slot(name) {
        tracing::debug!(prefix, slot, "dwrite COM call");
        let result = match prefix {
            "IDWriteFactory" => dispatch_factory(ctx, slot)?,
            "IDWriteFontCollection" => dispatch_collection(ctx, slot)?,
            "IDWriteFontFamily" => dispatch_family(ctx, slot)?,
            "IDWriteFontList" => dispatch_font_list(ctx, slot)?,
            "IDWriteFont" => dispatch_font(ctx, slot)?,
            "IDWriteFontFace" => dispatch_font_face(ctx, slot)?,
            "IDWriteGdiInterop" => dispatch_gdi_interop(ctx, slot)?,
            "IDWriteTextFormat" => dispatch_text_format(ctx, slot)?,
            "IDWriteTextLayout" => dispatch_text_layout(ctx, slot)?,
            "IDWriteTypography" => dispatch_typography(ctx, slot)?,
            "IDWriteRenderingParams" => dispatch_rendering_params(ctx, slot)?,
            "IDWriteGlyphRunAnalysis" => dispatch_glyph_run_analysis(ctx, slot)?,
            "IDWriteLocalizedStrings" => dispatch_localized_strings(ctx, slot)?,
            "IDWriteNumberSubstitution" => {
                let this = ctx.engine.read_rcx()?;
                match handle_iunknown(ctx, this, slot)? {
                    Some(result) => result,
                    None => ctx.finish(E_NOTIMPL)?,
                }
            }
            "IDWriteTextAnalyzer" => text_analyzer::dispatch(ctx, slot)?,
            "IDWriteFontFallback" => fallback::dispatch_font_fallback(ctx, slot)?,
            "IDWriteFontFallbackBuilder" => fallback::dispatch_font_fallback_builder(ctx, slot)?,
            "IDWriteFontSet" => font_set::dispatch_font_set(ctx, slot)?,
            "IDWriteFontSetBuilder" => font_set::dispatch_font_set_builder(ctx, slot)?,
            "IDWriteFontFaceReference" => font_set::dispatch_face_reference(ctx, slot)?,
            "IDWriteInMemoryFontFileLoader" => font_set::dispatch_in_memory_loader(ctx, slot)?,
            "IDWriteFontFile" => font_file::dispatch_font_file(ctx, slot)?,
            "IDWriteFontFileLoader" => font_file::dispatch_font_file_loader(ctx, slot)?,
            "IDWriteFontFileStream" => font_file::dispatch_font_file_stream(ctx, slot)?,
            _ => return Ok(None),
        };
        return Ok(Some(result));
    }
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

// ── argument helpers ───────────────────────────────────────────────────────

/// Read the `float` at positional argument `index`.
///
/// Win64 gives positions `0..=3` the register of their class — a float there
/// rides `XMM<index>`, which is why `CreateTextLayout`'s `maxWidth` is `XMM3`
/// and not `XMM0` — and positions `4` and up a stack slot, where the bits sit
/// in the slot's low dword.
fn read_f32_arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<f32> {
    if index < 4 {
        let snapshot = ctx.engine.snapshot_thread_context();
        let raw = snapshot.xmm.get(index).copied().unwrap_or(0);
        let bits = u32::try_from(raw & u128::from(u32::MAX)).unwrap_or(0);
        return Ok(f32::from_bits(bits));
    }
    let raw = arg(&mut *ctx.engine, index)?;
    let bits = u32::try_from(raw & u64::from(u32::MAX)).unwrap_or(0);
    Ok(f32::from_bits(bits))
}

/// Read a `UINT32` argument.
fn read_u32_arg(ctx: &mut HandlerContext<'_>, index: usize) -> Result<u32> {
    crate::kernel32::low_u32(arg(&mut *ctx.engine, index)?, "dwrite argument")
}

/// Read a `WCHAR const*` argument with its explicit length.
///
/// `length` of `u32::MAX` (and any length past the argument window) means "read
/// to the NUL", which is the shape `CreateTextLayout` accepts and the one the
/// name setters use when a guest passes its own string's length.
fn read_utf16_arg(ctx: &mut HandlerContext<'_>, address: u64, length: u32) -> Result<String> {
    if address == 0 {
        return Ok(String::new());
    }
    let window = usize::try_from(length)
        .unwrap_or(MAX_STRING_UNITS)
        .min(MAX_STRING_UNITS);
    if window == 0 {
        return Ok(String::new());
    }
    read_utf16_lossy(&mut *ctx.engine, address, window)
}

/// Return a `float` in `XMM0`, the Win64 float return register.
pub(crate) fn finish_f32(ctx: &mut HandlerContext<'_>, value: f32) -> Result<WinApiHandlerResult> {
    let bits = u64::from(value.to_bits());
    ctx.engine.write_xmm0(bits)?;
    ctx.finish(bits)
}

/// Store `value` through the `UINT32*` at argument `index`.
fn finish_u32(
    ctx: &mut HandlerContext<'_>,
    index: usize,
    value: u32,
) -> Result<WinApiHandlerResult> {
    let address = arg(&mut *ctx.engine, index)?;
    if address == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u32(&mut *ctx.engine, address, value)?;
    ctx.finish(S_OK)
}

/// Store `bytes` through the out-struct pointer at argument `index`.
fn finish_struct(
    ctx: &mut HandlerContext<'_>,
    index: usize,
    bytes: &[u8],
) -> Result<WinApiHandlerResult> {
    let address = arg(&mut *ctx.engine, index)?;
    if address == 0 {
        return ctx.finish(E_POINTER);
    }
    write_bytes(&mut *ctx.engine, address, bytes)?;
    ctx.finish(S_OK)
}

/// Answer `E_NOTIMPL`, nulling the out-pointer at `index` when it is non-NULL.
fn not_implemented(ctx: &mut HandlerContext<'_>, index: usize) -> Result<WinApiHandlerResult> {
    let address = arg(&mut *ctx.engine, index)?;
    if address != 0 {
        write_u64(&mut *ctx.engine, address, 0)?;
    }
    ctx.finish(E_NOTIMPL)
}

// ── object plumbing ────────────────────────────────────────────────────────

/// Create a COM object for `iface` and record it; `Ok(0)` when the guest heap
/// is exhausted.
fn forge(
    ctx: &mut HandlerContext<'_>,
    iface: HostComIface,
    slots: usize,
    record: ObjectRecord,
) -> Result<u64> {
    let object = alloc_host_com_object(&mut *ctx.engine, ctx.state, iface, slots)?;
    if object != 0 {
        ctx.state.dwrite().insert(object, record);
    }
    Ok(object)
}

/// Forge `record` and store it through the out-pointer at argument `index`.
fn finish_object(
    ctx: &mut HandlerContext<'_>,
    index: usize,
    iface: HostComIface,
    slots: usize,
    record: ObjectRecord,
) -> Result<WinApiHandlerResult> {
    let out = arg(&mut *ctx.engine, index)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    let object = forge(ctx, iface, slots, record)?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// The `IUnknown` slots (0, 1, 2), shared by every DirectWrite object.
fn handle_iunknown(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<Option<WinApiHandlerResult>> {
    match slot {
        // 0: QueryInterface(this, riid, ppvObject)
        0 => {
            let riid_ptr = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            if riid_ptr != 0 {
                let mut iid = [0u8; 16];
                read_bytes(&mut *ctx.engine, riid_ptr, &mut iid)?;
                let answers = iid == IID_IUNKNOWN || ctx.state.dwrite().iids(this).contains(&iid);
                if answers {
                    ctx.state.dwrite().add_ref(this);
                    write_u64(&mut *ctx.engine, ppv, this)?;
                    return Ok(Some(ctx.finish(S_OK)?));
                }
            }
            Ok(Some(ctx.finish(E_NOINTERFACE)?))
        }
        // 1: AddRef
        1 => {
            let refcount = ctx.state.dwrite().add_ref(this);
            Ok(Some(ctx.finish(u64::from(refcount))?))
        }
        // 2: Release
        2 => {
            let refcount = ctx.state.dwrite().release(this);
            Ok(Some(ctx.finish(u64::from(refcount))?))
        }
        _ => Ok(None),
    }
}

// ── DWriteCreateFactory ────────────────────────────────────────────────────

/// `HRESULT DWriteCreateFactory(DWRITE_FACTORY_TYPE, REFIID, IUnknown **)`
///
/// The shared/isolated distinction has no meaning here — WIE has no cross-lane
/// font cache to isolate — so both values build the same factory. The factory's
/// vtable spans every interface up to `IDWriteFactory6`, so each versioned IID
/// is accepted for the same object. Anything else is `E_INVALIDARG`, which is
/// what DirectWrite answers for an unknown enum value.
fn handle_dwrite_create_factory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let factory_type =
        crate::kernel32::low_u32(ctx.engine.read_rcx()?, "DWriteCreateFactory type")?;
    let iid_ptr = ctx.engine.read_rdx()?;
    let pp_factory = ctx.engine.read_r8()?;
    if pp_factory == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, pp_factory, 0)?;
    if factory_type > 1 {
        return ctx.finish(E_INVALIDARG);
    }
    if iid_ptr != 0 {
        let mut iid = [0u8; 16];
        read_bytes(&mut *ctx.engine, iid_ptr, &mut iid)?;
        if iid != IID_IUNKNOWN && !ObjectRecord::Factory.iids().contains(&iid) {
            return ctx.finish(E_NOINTERFACE);
        }
    }
    let object = forge(
        ctx,
        HostComIface::DWriteFactory,
        FACTORY_SLOTS,
        ObjectRecord::Factory,
    )?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, pp_factory, object)?;
    ctx.finish(S_OK)
}

// ── IDWriteFactory (24 slots) ──────────────────────────────────────────────

/// `IDWriteFactory`.
fn dispatch_factory(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    match slot {
        // 3: GetSystemFontCollection(ppCollection, checkForUpdates)
        3 => finish_system_font_collection(ctx, 1),
        // 4: CreateCustomFontCollection(loader, key, keySize, ppCollection)
        4 => custom_font::factory_create_custom_collection(ctx),
        // 5, 6: Register/UnregisterFontCollectionLoader(loader) — see 13, 14.
        5 | 6 => ctx.finish(S_OK),
        // 7: CreateFontFileReference(path, lastWriteTime, ppFile)
        7 => font_file::factory_create_file(ctx),
        // 8: CreateCustomFontFileReference(key, keySize, loader, ppFile)
        8 => custom_font::factory_create_custom_file(ctx),
        // 9: CreateFontFace(type, files, count, index, simulations, ppFace)
        9 => font_file::factory_create_font_face(ctx),
        // 10: CreateRenderingParams(ppParams)
        10 => finish_object(
            ctx,
            1,
            HostComIface::DWriteRenderingParams,
            RENDERING_PARAMS_SLOTS,
            ObjectRecord::RenderingParams(RenderingParamsRecord::default()),
        ),
        // 11: CreateMonitorRenderingParams(monitor, ppParams)
        11 => finish_object(
            ctx,
            2,
            HostComIface::DWriteRenderingParams,
            RENDERING_PARAMS_SLOTS,
            ObjectRecord::RenderingParams(RenderingParamsRecord::default()),
        ),
        // 12: CreateCustomRenderingParams(gamma, enhancedContrast, clearTypeLevel,
        //     pixelGeometry, renderingMode, ppParams)
        12 => create_custom_rendering_params(ctx, false, 6),
        // 13, 14: Register/UnregisterFontFileLoader(loader) — a registration
        // only licenses a loader for slot 8, which takes the loader itself and
        // is done with it when it returns.
        13 | 14 => ctx.finish(S_OK),
        // 15: CreateTextFormat(family, collection, weight, style, stretch,
        //     fontSize, locale, ppFormat)
        15 => {
            let family_ptr = arg(&mut *ctx.engine, 1)?;
            let family = read_utf16_arg(ctx, family_ptr, u32::MAX)?;
            let collection = arg(&mut *ctx.engine, 2)?;
            let weight = read_u32_arg(ctx, 3)?;
            let style = read_u32_arg(ctx, 4)?;
            let stretch = read_u32_arg(ctx, 5)?;
            let font_size = read_f32_arg(ctx, 6)?;
            let locale_ptr = arg(&mut *ctx.engine, 7)?;
            let locale = read_utf16_arg(ctx, locale_ptr, u32::MAX)?;
            if weight == 0 || weight > 999 || style > FONT_STYLE_ITALIC || stretch > 9 {
                return ctx.finish(E_INVALIDARG);
            }
            let format = TextFormatRecord {
                faces: collection_faces(ctx, collection),
                family: pick(family, DEFAULT_FAMILY),
                locale: pick(locale, DEFAULT_LOCALE),
                collection,
                axes: FaceAxes {
                    weight,
                    style,
                    stretch,
                },
                font_size: if font_size > 0.0 { font_size } else { 12.0 },
                ..TextFormatRecord::default()
            };
            finish_object(
                ctx,
                8,
                HostComIface::DWriteTextFormat,
                TEXT_FORMAT_SLOTS,
                ObjectRecord::TextFormat(Box::new(format)),
            )
        }
        // 16: CreateTypography(ppTypography)
        16 => finish_object(
            ctx,
            1,
            HostComIface::DWriteTypography,
            TYPOGRAPHY_SLOTS,
            ObjectRecord::Typography(TypographyRecord::default()),
        ),
        // 17: GetGdiInterop(ppGdiInterop)
        17 => finish_object(
            ctx,
            1,
            HostComIface::DWriteGdiInterop,
            GDI_INTEROP_SLOTS,
            ObjectRecord::GdiInterop,
        ),
        // 18: CreateTextLayout(string, length, format, maxWidth, maxHeight, ppLayout)
        18 => {
            let string_ptr = arg(&mut *ctx.engine, 1)?;
            let length = read_u32_arg(ctx, 2)?;
            let format_ptr = arg(&mut *ctx.engine, 3)?;
            let max_width = read_f32_arg(ctx, 4)?;
            let max_height = read_f32_arg(ctx, 5)?;
            let format = match ctx.state.dwrite().text_format(format_ptr) {
                Some(format) => format.clone(),
                None => return ctx.finish(E_INVALIDARG),
            };
            let text = read_utf16_arg(ctx, string_ptr, length)?;
            let layout = TextLayoutRecord {
                format,
                spans: Vec::new(),
                units: text.encode_utf16().collect(),
                max_width,
                max_height,
                measured: None,
            };
            finish_object(
                ctx,
                6,
                HostComIface::DWriteTextLayout,
                TEXT_LAYOUT_SLOTS,
                ObjectRecord::TextLayout(Box::new(layout)),
            )
        }
        // 19: CreateGdiCompatibleTextLayout(..., ppLayout)
        19 => not_implemented(ctx, 9),
        // 20: CreateEllipsisTrimmingSign(format, ppSign)
        20 => not_implemented(ctx, 2),
        // 21: CreateTextAnalyzer(ppAnalyzer)
        21 => text_analyzer::factory_create(ctx),
        // 22: CreateNumberSubstitution(method, locale, ignoreUserOverride, ppSubstitution)
        22 => {
            if read_u32_arg(ctx, 1)? > NUMBER_SUBSTITUTION_TRADITIONAL {
                return ctx.finish(E_INVALIDARG);
            }
            finish_object(
                ctx,
                4,
                HostComIface::DWriteNumberSubstitution,
                NUMBER_SUBSTITUTION_SLOTS,
                ObjectRecord::NumberSubstitution,
            )
        }
        // 23: CreateGlyphRunAnalysis(glyphRun, pixelsPerDip, transform, renderingMode,
        //     measuringMode, baselineOriginX, baselineOriginY, ppAnalysis)
        23 => factory_create_glyph_run_analysis_v1(ctx),
        // ── IDWriteFactory1 ────────────────────────────────────────────────
        // 24: GetEudcFontCollection(ppCollection, checkForUpdates)
        24 => not_implemented(ctx, 1),
        // 25: CreateCustomRenderingParams(gamma, enhancedContrast,
        //     grayscaleContrast, clearTypeLevel, pixelGeometry, renderingMode,
        //     ppParams)
        25 => create_custom_rendering_params(ctx, true, 7),
        // ── IDWriteFactory2 ────────────────────────────────────────────────
        // 26: GetSystemFontFallback(ppFallback)
        26 => finish_object(
            ctx,
            1,
            HostComIface::DWriteFontFallback,
            fallback::FONT_FALLBACK_SLOTS,
            ObjectRecord::FontFallback(Arc::default()),
        ),
        // 27: CreateFontFallbackBuilder(ppBuilder)
        27 => finish_object(
            ctx,
            1,
            HostComIface::DWriteFontFallbackBuilder,
            fallback::FONT_FALLBACK_BUILDER_SLOTS,
            ObjectRecord::FontFallbackBuilder(Vec::new()),
        ),
        // 28: TranslateColorGlyphRun(originX, originY, run, description,
        //     measuringMode, transform, palette, ppLayers)
        28 => no_color_layers(ctx),
        // 29: CreateCustomRenderingParams(..., renderingMode, gridFitMode, ppParams)
        29 => create_custom_rendering_params(ctx, true, 8),
        // 30: CreateGlyphRunAnalysis(glyphRun, transform, renderingMode, measuringMode,
        //     gridFitMode, antialiasMode, originX, originY, ppAnalysis) — the
        // Factory2/3 overload (no `pixelsPerDip`), the one Qt's font engine calls.
        30 | 31 => factory_create_glyph_run_analysis_v2(ctx),
        // ── IDWriteFactory3 ────────────────────────────────────────────────
        // 31 shares slot 30's body (the Factory3 overload only widens the
        // rendering-mode enum).
        // 32: CreateCustomRenderingParams(...) — same signature as slot 29.
        32 => create_custom_rendering_params(ctx, true, 8),
        // 33: CreateFontFaceReference(file, index, simulations, ppReference)
        33 => font_set::factory_create_face_reference(ctx, 4),
        // 34: CreateFontFaceReference(filePath, lastWriteTime, index, simulations,
        //     ppReference)
        34 => not_implemented(ctx, 5),
        // 35: GetSystemFontSet(ppFontSet)
        35 => font_set::finish_font_set(ctx, 1, font_set::FontSetRecord::System),
        // 36: CreateFontSetBuilder(ppFontSetBuilder)
        36 => font_set::factory_create_builder(ctx),
        // 37: CreateFontCollectionFromFontSet(fontSet, ppCollection)
        37 => font_set::factory_create_collection(ctx, 2),
        // 38: GetSystemFontCollection(includeDownloadable, ppCollection,
        //     checkForUpdates)
        38 => finish_system_font_collection(ctx, 2),
        // 39: GetFontDownloadQueue(ppQueue)
        39 => not_implemented(ctx, 1),
        // ── IDWriteFactory4 ────────────────────────────────────────────────
        // 40: TranslateColorGlyphRun(origin, run, description, formats,
        //     measuringMode, transform, palette, ppLayers)
        40 => no_color_layers(ctx),
        // 41, 42: ComputeGlyphOrigins(...) — the out-parameter is a caller
        // array, so there is no pointer to null.
        41 | 42 => ctx.finish(E_NOTIMPL),
        // ── IDWriteFactory5 ────────────────────────────────────────────────
        // 43: CreateFontSetBuilder(ppBuilder)
        43 => font_set::factory_create_builder(ctx),
        // 44: CreateInMemoryFontFileLoader(ppLoader)
        44 => finish_object(
            ctx,
            1,
            HostComIface::DWriteInMemoryFontFileLoader,
            font_set::IN_MEMORY_LOADER_SLOTS,
            ObjectRecord::InMemoryLoader { files: 0 },
        ),
        // 45: CreateHttpFontFileLoader(referrerUrl, fileListUrl, ppLoader)
        45 => not_implemented(ctx, 3),
        // 46: AnalyzeContainerType(data) — returns a `DWRITE_CONTAINER_TYPE`,
        // not an `HRESULT`; `DWRITE_CONTAINER_TYPE_UNKNOWN` is 0.
        46 => ctx.finish(0),
        // 47: UnpackFontFile(containerType, data, dataSize, ppUnpackedFontFile)
        47 => not_implemented(ctx, 4),
        // ── IDWriteFactory6 ────────────────────────────────────────────────
        // 48: CreateFontFaceReference(file, index, simulations, axisValues,
        //     axisCount, ppFaceReference)
        48 => font_set::factory_create_face_reference(ctx, 6),
        // 49: CreateFontResource(file, index, ppFontResource)
        49 => not_implemented(ctx, 3),
        // 50: GetSystemFontSet(includeDownloadable, ppFontSet)
        50 => not_implemented(ctx, 2),
        // 51: GetSystemFontCollection(includeDownloadable, familyModel,
        //     ppCollection)
        51 => finish_system_font_collection(ctx, 3),
        // 52: CreateFontCollectionFromFontSet(fontSet, familyModel, ppCollection)
        52 => font_set::factory_create_collection(ctx, 3),
        // 53: CreateFontSetBuilder(ppBuilder)
        53 => not_implemented(ctx, 1),
        // 54: CreateTextFormat(familyName, collection, weight, stretch, style,
        //     fontSize, localeName, ppFormat)
        54 => not_implemented(ctx, 7),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Forge the system font collection and store it through the out-pointer at
/// `out_index` — the collection every `GetSystemFontCollection` version
/// (`IDWriteFactory` slot 3, `Factory3` slot 38, `Factory6` slot 51) hands out.
///
/// The family model (typographic vs. natural) has no effect: WIE enumerates
/// one flat list of system families either way.
fn finish_system_font_collection(
    ctx: &mut HandlerContext<'_>,
    out_index: usize,
) -> Result<WinApiHandlerResult> {
    finish_object(
        ctx,
        out_index,
        HostComIface::DWriteFontCollection,
        COLLECTION_SLOTS,
        ObjectRecord::Collection(CollectionRecord {
            families: None,
            custom: Arc::default(),
        }),
    )
}

/// `IDWriteFactory::CreateCustomRenderingParams` (slots 12, 25, 29, 32).
///
/// The later versions insert a grayscale contrast after the enhanced one
/// (`has_grayscale`) and, from `Factory2`, a grid-fit mode before the
/// out-pointer at `out_index`; neither changes how WIE rasterizes.
fn create_custom_rendering_params(
    ctx: &mut HandlerContext<'_>,
    has_grayscale: bool,
    out_index: usize,
) -> Result<WinApiHandlerResult> {
    let rest = if has_grayscale { 4 } else { 3 };
    let params = RenderingParamsRecord {
        gamma: read_f32_arg(ctx, 1)?,
        enhanced_contrast: read_f32_arg(ctx, 2)?,
        grayscale_enhanced_contrast: if has_grayscale {
            read_f32_arg(ctx, 3)?
        } else {
            DEFAULT_GRAYSCALE_ENHANCED_CONTRAST
        },
        clear_type_level: read_f32_arg(ctx, rest)?,
        pixel_geometry: read_u32_arg(ctx, rest + 1)?,
        rendering_mode: read_u32_arg(ctx, rest + 2)?,
    };
    finish_object(
        ctx,
        out_index,
        HostComIface::DWriteRenderingParams,
        RENDERING_PARAMS_SLOTS,
        ObjectRecord::RenderingParams(params),
    )
}

/// `TranslateColorGlyphRun` for a run with no color layers, which is every run:
/// `IsColorFont` answers FALSE for all faces.
fn no_color_layers(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let layers = arg(&mut *ctx.engine, 8)?;
    if layers != 0 {
        write_u64(&mut *ctx.engine, layers, 0)?;
    }
    ctx.finish(DWRITE_E_NOCOLOR)
}

/// The faces of the custom collection behind `object`; none for the system's.
fn collection_faces(ctx: &mut HandlerContext<'_>, object: u64) -> Arc<[FontFaceRecord]> {
    ctx.state
        .dwrite()
        .collection(object)
        .map(|record| Arc::clone(&record.custom))
        .unwrap_or_default()
}

/// `text` when it is non-empty, `fallback` otherwise.
fn pick(text: String, fallback: &str) -> String {
    if text.is_empty() {
        fallback.to_owned()
    } else {
        text
    }
}

// ── IDWriteFontCollection (7 slots) ────────────────────────────────────────

/// `IDWriteFontCollection`.
fn dispatch_collection(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    match slot {
        // 3: GetFontFamilyCount()
        3 => {
            let count = ctx.state.dwrite().collection(this).map_or(0, |record| {
                u32::try_from(record.families().len()).unwrap_or(u32::MAX)
            });
            ctx.finish(u64::from(count))
        }
        // 4: GetFontFamily(index, ppFamily)
        4 => collection_get_font_family(ctx, this),
        // 5: FindFamilyName(name, index, exists)
        5 => {
            let name_ptr = arg(&mut *ctx.engine, 1)?;
            let name = read_utf16_arg(ctx, name_ptr, u32::MAX)?;
            let index_out = arg(&mut *ctx.engine, 2)?;
            let exists_out = arg(&mut *ctx.engine, 3)?;
            if index_out == 0 || exists_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let found = {
                let state = ctx.state.dwrite();
                state
                    .collection(this)
                    .and_then(|record| find_family(record, &name))
            };
            let (index, exists) = found.unwrap_or((u32::MAX, false));
            write_u32(&mut *ctx.engine, index_out, index)?;
            write_u32(&mut *ctx.engine, exists_out, u32::from(exists))?;
            ctx.finish(S_OK)
        }
        // 6: GetFontFromFontFace(fontFace, ppFont)
        6 => not_implemented(ctx, 2),
        // ── IDWriteFontCollection1 ─────────────────────────────────────────
        // 7: GetFontSet(ppFontSet)
        7 => font_set::collection_get_font_set(ctx, this),
        // 8: GetFontFamily(index, ppFamily) — the v1 overload.
        8 => collection_get_font_family(ctx, this),
        // ── IDWriteFontCollection2 ─────────────────────────────────────────
        // 9: GetFontFamily(index, ppFamily) — the v2 overload.
        9 => collection_get_font_family(ctx, this),
        // 10: GetMatchingFonts(familyName, axisValues, axisCount, ppFontList)
        10 => not_implemented(ctx, 4),
        // 11: GetFontFamilyModel() — the model `Factory6::GetSystemFontCollection`
        // was asked for; WIE builds the same flat list either way.
        11 => ctx.finish(u64::from(FONT_FAMILY_MODEL_TYPOGRAPHIC)),
        // 12: GetFontSet(ppFontSet)
        12 => not_implemented(ctx, 1),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDWriteFontCollection::GetFontFamily(index, ppFamily)` (slots 4, 8, 9 —
/// every version redeclares it with the same signature).
fn collection_get_font_family(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let index = read_u32_arg(ctx, 1)?;
    let family = ctx
        .state
        .dwrite()
        .collection(this)
        .and_then(|record| record.family(this, index));
    let Some(family) = family else {
        return ctx.finish(E_INVALIDARG);
    };
    finish_object(
        ctx,
        2,
        HostComIface::DWriteFontFamily,
        FAMILY_SLOTS,
        ObjectRecord::Family(family),
    )
}

/// The collection index of `name`: an exact case-insensitive match first, then
/// the database's canonical spelling of it (a guest asking for `"helvetica"`
/// finds `"Helvetica"`). `None` for a miss, or for an empty collection.
fn find_family(record: &CollectionRecord, name: &str) -> Option<(u32, bool)> {
    if let Some((index, _)) = record
        .families()
        .iter()
        .enumerate()
        .find(|(_, family)| family.eq_ignore_ascii_case(name))
    {
        return Some((u32::try_from(index).unwrap_or(u32::MAX), true));
    }
    let canonical = canonical_family(font_db(), name)?;
    let (index, _) = record
        .families()
        .iter()
        .enumerate()
        .find(|(_, family)| family.as_str() == canonical)?;
    Some((u32::try_from(index).unwrap_or(u32::MAX), true))
}

// ── IDWriteFontFamily (9 slots) ────────────────────────────────────────────

/// `IDWriteFontFamily`.
fn dispatch_family(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    match slot {
        // 3: GetFontCollection(ppCollection)
        3 => {
            let collection = ctx
                .state
                .dwrite()
                .family(this)
                .map_or(0, |record| record.collection);
            if collection == 0 {
                let out = arg(&mut *ctx.engine, 1)?;
                if out == 0 {
                    return ctx.finish(E_POINTER);
                }
                return finish_object_failed(ctx, out);
            }
            ctx.state.dwrite().add_ref(collection);
            let out = arg(&mut *ctx.engine, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, out, collection)?;
            ctx.finish(S_OK)
        }
        // 4: GetFontCount()
        4 => {
            let count = ctx.state.dwrite().family(this).map_or(0, |record| {
                u32::try_from(record.faces.len()).unwrap_or(u32::MAX)
            });
            ctx.finish(u64::from(count))
        }
        // 5: GetFont(index, ppFont)
        5 | 10 => family_get_font(ctx, this),
        // 6: GetFamilyNames(ppNames)
        6 => {
            let name = ctx
                .state
                .dwrite()
                .family(this)
                .map(|record| record.name.clone());
            let Some(name) = name else {
                return ctx.finish(E_INVALIDARG);
            };
            finish_object(
                ctx,
                1,
                HostComIface::DWriteLocalizedStrings,
                LOCALIZED_STRINGS_SLOTS,
                ObjectRecord::LocalizedStrings(LocalizedStringsRecord::single(name)),
            )
        }
        // 7: GetFirstMatchingFont(weight, stretch, style, ppFont)
        7 => {
            let axes = FaceAxes {
                weight: read_u32_arg(ctx, 1)?,
                style: read_u32_arg(ctx, 3)?,
                stretch: read_u32_arg(ctx, 2)?,
            };
            let font = {
                let state = ctx.state.dwrite();
                state.family(this).map(|record| best_face(record, axes))
            };
            let Some(font) = font else {
                return ctx.finish(E_INVALIDARG);
            };
            finish_object(
                ctx,
                4,
                HostComIface::DWriteFont,
                FONT_SLOTS,
                ObjectRecord::Font(font),
            )
        }
        // 8: GetMatchingFonts(weight, stretch, style, ppFonts)
        8 => family_get_matching_fonts(ctx, this, 4),
        // ── IDWriteFontFamily1 ─────────────────────────────────────────────
        // 9: GetFontLocality() — every face WIE serves is already loaded.
        9 => ctx.finish(u64::from(DWRITE_LOCALITY_LOCAL)),
        // 10: GetFont(index, ppFont) — the v1 overload (shares slot 5).
        // 11: GetFontFaceReference(ppFaceReference)
        11 => not_implemented(ctx, 2),
        // ── IDWriteFontFamily2 ─────────────────────────────────────────────
        // 12: GetMatchingFonts(axisValues, axisCount, ppFontList)
        12 => family_get_matching_fonts(ctx, this, 3),
        // 13: GetFontSet(ppFontSet)
        13 => not_implemented(ctx, 1),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDWriteFontFamily::GetFont(index, ppFont)` (slots 5 and 10).
fn family_get_font(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let index = read_u32_arg(ctx, 1)?;
    let font = {
        let state = ctx.state.dwrite();
        state.family(this).and_then(|record| {
            record
                .faces
                .get(usize::try_from(index).unwrap_or(usize::MAX))
                .cloned()
        })
    };
    let Some(font) = font else {
        return ctx.finish(E_INVALIDARG);
    };
    finish_object(
        ctx,
        2,
        HostComIface::DWriteFont,
        FONT_SLOTS,
        ObjectRecord::Font(font),
    )
}

/// `IDWriteFontFamily::GetMatchingFonts` — slot 8 (weight/stretch/style, out at
/// 4) and slot 12 (axis values, out at 3).
///
/// Both versions return the family's every face ranked against the requested
/// axes; WIE's flat list carries no ranking of its own, so the family's face
/// order is what the guest iterates.
fn family_get_matching_fonts(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    out_index: usize,
) -> Result<WinApiHandlerResult> {
    let list = {
        let state = ctx.state.dwrite();
        state.family(this).map(|record| ListRecord {
            collection: record.collection,
            fonts: record.faces.clone(),
        })
    };
    let Some(list) = list else {
        return ctx.finish(E_INVALIDARG);
    };
    finish_object(
        ctx,
        out_index,
        HostComIface::DWriteFontList,
        FONT_LIST_SLOTS,
        ObjectRecord::List(list),
    )
}

/// Null the out-pointer at `address` and report that the object has no owner.
fn finish_object_failed(ctx: &mut HandlerContext<'_>, address: u64) -> Result<WinApiHandlerResult> {
    write_u64(&mut *ctx.engine, address, 0)?;
    ctx.finish(E_FAIL)
}

/// The face `family` resolves to under the requested axes, or the default face
/// when the host has no such family.
fn best_face(family: &FamilyRecord, axes: FaceAxes) -> FontFaceRecord {
    let custom = family
        .faces
        .iter()
        .filter(|face| face.custom.is_some())
        .min_by_key(|face| face.axes.distance(axes));
    custom.cloned().unwrap_or_else(|| FontFaceRecord {
        family: family.name.clone(),
        axes: best_system_axes(&family.name, axes),
        custom: None,
    })
}

/// The axes of the installed face `family` resolves to.
fn best_system_axes(family: &str, axes: FaceAxes) -> FaceAxes {
    resolve_face(family, axes)
        .and_then(|id| font_db().face(id).map(FaceAxes::of))
        .unwrap_or_default()
}

// ── IDWriteFont (14 slots) ─────────────────────────────────────────────────

/// `IDWriteFont`.
fn dispatch_font(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    let font = ctx.state.dwrite().font(this).cloned();
    let Some(font) = font else {
        return ctx.finish(E_INVALIDARG);
    };
    match slot {
        // 3: GetFontFamily(ppFamily)
        3 => finish_object(
            ctx,
            1,
            HostComIface::DWriteFontFamily,
            FAMILY_SLOTS,
            ObjectRecord::Family(FamilyRecord {
                collection: 0,
                faces: match font.custom {
                    Some(_) => vec![font.clone()],
                    None => system_faces(&font.family),
                },
                name: font.family.clone(),
            }),
        ),
        // 4: GetWeight()
        4 => ctx.finish(u64::from(font.axes.weight)),
        // 5: GetStretch()
        5 => ctx.finish(u64::from(font.axes.stretch)),
        // 6: GetStyle()
        6 => ctx.finish(u64::from(font.axes.style)),
        // 7: IsSymbolFont() — `fontdb` carries no `fsSelection` symbol flag and
        // probing the cmap costs a font-file load per font object, which an
        // enumeration would pay hundreds of times. FALSE is the answer for every
        // modern face; a legacy symbol font also needs a glyph-index path WIE
        // does not expose, so a guest could not draw from it either way.
        7 => ctx.finish(0),
        // 8: GetFaceNames(ppNames)
        8 => {
            let name = font
                .post_script_name()
                .unwrap_or_else(|| font.family.clone());
            finish_object(
                ctx,
                1,
                HostComIface::DWriteLocalizedStrings,
                LOCALIZED_STRINGS_SLOTS,
                ObjectRecord::LocalizedStrings(LocalizedStringsRecord::single(name)),
            )
        }
        // 9: GetInformationalStrings(id, ppStrings, exists)
        9 => finish_informational_strings(ctx, &font),
        // 10: GetSimulations()
        10 => ctx.finish(0),
        // 11: GetMetrics(metrics)
        11 => {
            let Some(metrics) = font.metrics() else {
                return ctx.finish(E_FAIL);
            };
            finish_struct(ctx, 1, &metrics.to_bytes())
        }
        // 12: HasCharacter(unicodeValue, exists)
        12 => {
            let codepoint = read_u32_arg(ctx, 1)?;
            let exists_out = arg(&mut *ctx.engine, 2)?;
            if exists_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let present = char::from_u32(codepoint)
                .and_then(|ch| font.font().map(|font| font.glyph_id(ch)))
                .is_some_and(|glyph| glyph.0 != NOTDEF_GLYPH);
            write_u32(&mut *ctx.engine, exists_out, u32::from(present))?;
            ctx.finish(S_OK)
        }
        // 13: CreateFontFace(ppFontFace)
        13 | 19 => finish_object(
            ctx,
            1,
            HostComIface::DWriteFontFace,
            FONT_FACE_SLOTS,
            ObjectRecord::Face(font),
        ),
        // ── IDWriteFont1 ───────────────────────────────────────────────────
        // 14: GetMetrics(metrics) — `DWRITE_FONT_METRICS1`, the base metrics
        // extended with the glyph box and sub/superscript boxes.
        14 => {
            let Some(metrics) = font.metrics1_bytes() else {
                return ctx.finish(E_FAIL);
            };
            finish_struct(ctx, 1, &metrics)
        }
        // 15: GetPanose(panose) — `fontdb` carries no PANOSE; the all-zero
        // record is the "no classification" answer.
        15 => finish_struct(ctx, 1, &[0u8; 10]),
        // 16: GetUnicodeRanges(maxRangeCount, ranges, actualRangeCount)
        16 => finish_unicode_ranges(ctx, &font.unicode_ranges()),
        // 17: IsMonospacedFont()
        17 => ctx.finish(0),
        // ── IDWriteFont2 ───────────────────────────────────────────────────
        // 18: IsColorFont()
        18 => ctx.finish(0),
        // ── IDWriteFont3 ───────────────────────────────────────────────────
        // 19: CreateFontFace(ppFontFace) — shares slot 13's body.
        // 20: Equals(font)
        20 => {
            let other = arg(&mut *ctx.engine, 1)?;
            let equal = matches!(
                ctx.state.dwrite().record(other),
                Some(ObjectRecord::Font(other)) if font.same(other)
            );
            ctx.finish(u64::from(equal))
        }
        // 21: GetFontFaceReference(ppFaceReference)
        21 => not_implemented(ctx, 2),
        // 22: HasCharacter(unicodeValue, exists)
        22 => {
            let codepoint = read_u32_arg(ctx, 1)?;
            let exists_out = arg(&mut *ctx.engine, 2)?;
            if exists_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let present = char::from_u32(codepoint)
                .and_then(|ch| font.font().map(|font| font.glyph_id(ch)))
                .is_some_and(|glyph| glyph.0 != NOTDEF_GLYPH);
            write_u32(&mut *ctx.engine, exists_out, u32::from(present))?;
            ctx.finish(S_OK)
        }
        // 23: GetLocality()
        23 => ctx.finish(u64::from(DWRITE_LOCALITY_LOCAL)),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDWriteFont1::GetUnicodeRanges` / `IDWriteFontFace1::GetUnicodeRanges`
/// (font slot 16, face slot 21 — identical signatures).
fn finish_unicode_ranges(
    ctx: &mut HandlerContext<'_>,
    ranges: &[(u32, u32)],
) -> Result<WinApiHandlerResult> {
    let actual_out = arg(&mut *ctx.engine, 3)?;
    if actual_out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u32(
        &mut *ctx.engine,
        actual_out,
        u32::try_from(ranges.len()).unwrap_or(u32::MAX),
    )?;
    let max_range_count = read_u32_arg(ctx, 1)?;
    let ranges_ptr = arg(&mut *ctx.engine, 2)?;
    if ranges_ptr == 0 || ranges.is_empty() {
        return ctx.finish(S_OK);
    }
    let capacity = usize::try_from(max_range_count).unwrap_or(0);
    if capacity < ranges.len() {
        return ctx.finish(E_NOT_SUFFICIENT_BUFFER);
    }
    let mut bytes = Vec::with_capacity(ranges.len() * 8);
    for (first, last) in ranges {
        bytes.extend_from_slice(&first.to_le_bytes());
        bytes.extend_from_slice(&last.to_le_bytes());
    }
    write_bytes(&mut *ctx.engine, ranges_ptr, &bytes)?;
    ctx.finish(S_OK)
}

/// The cmap's Unicode coverage of one face, as merged `[first, last]` ranges.
///
/// Built from `ab_glyph`'s cmap iteration (`codepoint_ids`), so a face that
/// covers exactly what its character map says is what the guest sees. A face
/// with no mapped codepoints at all reports the Basic Latin block rather than
/// an empty list, which callers treat as "one range" and not "no font".
fn unicode_ranges(font: &FontArc) -> Vec<(u32, u32)> {
    let mut codepoints: Vec<u32> = font.codepoint_ids().map(|(_, ch)| u32::from(ch)).collect();
    codepoints.sort_unstable();
    codepoints.dedup();
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for codepoint in codepoints {
        match ranges.last_mut() {
            Some((_, last)) if codepoint == *last + 1 => *last = codepoint,
            _ => ranges.push((codepoint, codepoint)),
        }
    }
    if ranges.is_empty() {
        ranges.push((0x0000, 0xFFFF));
    }
    ranges
}

// ── IDWriteFontFace (18 slots) ─────────────────────────────────────────────

/// `IDWriteFontFace`.
fn dispatch_font_face(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    // A `GetGlyphRunOutline` re-entry returns into this dispatch with the
    // guest sink's `this` in RCX, so the in-flight check must precede the face
    // lookup — the face's address exists only on the first entry. The handler
    // ignores the record on that path.
    if slot == 14 && guest_call::in_flight(ctx)?.is_some() {
        return font_face_get_glyph_run_outline(ctx, &FontFaceRecord::default());
    }
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    let face = ctx.state.dwrite().face(this).cloned();
    let Some(face) = face else {
        return ctx.finish(E_INVALIDARG);
    };
    match slot {
        // 3: GetType()
        3 => {
            let kind = face.kind();
            ctx.finish(u64::from(kind))
        }
        // 4: GetFiles(numberOfFiles, fontFiles)
        4 => font_file::face_get_files(ctx, &face),
        // 5: GetIndex()
        5 => {
            let index = face.index();
            ctx.finish(u64::from(index))
        }
        // 6: GetSimulations()
        6 => ctx.finish(0),
        // 7: IsSymbolFont() — see `IDWriteFont::IsSymbolFont`.
        7 => ctx.finish(0),
        // 8: GetMetrics(metrics)
        8 => {
            let Some(metrics) = face.metrics() else {
                return ctx.finish(E_FAIL);
            };
            finish_struct(ctx, 1, &metrics.to_bytes())
        }
        // 9: GetGlyphCount()
        9 => {
            let count = face.font().map_or(0, |font| {
                u32::try_from(font.glyph_count()).unwrap_or(u32::MAX)
            });
            ctx.finish(u64::from(count))
        }
        // 10: GetDesignGlyphMetrics(glyphIndices, glyphCount, glyphMetrics, isSideways)
        10 => {
            let indices_ptr = arg(&mut *ctx.engine, 1)?;
            let glyph_count = read_u32_arg(ctx, 2)?;
            let metrics_ptr = arg(&mut *ctx.engine, 3)?;
            if indices_ptr == 0 || metrics_ptr == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(font) = face.font() else {
                return ctx.finish(E_FAIL);
            };
            let count = usize::try_from(glyph_count).unwrap_or(0);
            let out = glyph_metrics_rows(ctx, &font, indices_ptr, count)?;
            write_bytes(&mut *ctx.engine, metrics_ptr, &out)?;
            ctx.finish(S_OK)
        }
        // 11: GetGlyphIndices(codepoints, glyphCount, glyphIndices)
        11 => {
            let codepoints_ptr = arg(&mut *ctx.engine, 1)?;
            let glyph_count = read_u32_arg(ctx, 2)?;
            let indices_ptr = arg(&mut *ctx.engine, 3)?;
            if codepoints_ptr == 0 || indices_ptr == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(font) = face.font() else {
                return ctx.finish(E_FAIL);
            };
            let count = usize::try_from(glyph_count).unwrap_or(0);
            let mut out = Vec::with_capacity(count.saturating_mul(2));
            for slot_index in 0..count {
                let address =
                    codepoints_ptr.saturating_add(u64::try_from(slot_index).unwrap_or(0) * 4);
                let codepoint = crate::guest_memory::read_u32(&mut *ctx.engine, address)?;
                let glyph = char::from_u32(codepoint)
                    .map(|ch| font.glyph_id(ch).0)
                    .unwrap_or(NOTDEF_GLYPH);
                out.extend_from_slice(&glyph.to_le_bytes());
            }
            write_bytes(&mut *ctx.engine, indices_ptr, &out)?;
            ctx.finish(S_OK)
        }
        // 12: TryGetFontTable(openTypeTableTag, tableData, tableSize, tableContext, exists)
        12 => try_get_font_table(ctx, &face),
        // 13: ReleaseFontTable(tableContext)
        13 => release_font_table(ctx),
        // 14: GetGlyphRunOutline(emSize, glyphIndices, glyphAdvances,
        //     glyphOffsets, glyphCount, isSideways, isRtl, geometrySink) —
        // traced with `ab_glyph` and fed to the guest's geometry sink through
        // a guest_call script.
        14 => font_face_get_glyph_run_outline(ctx, &face),
        // 15: GetRecommendedRenderingMode.
        15 => ctx.finish(E_NOTIMPL),
        // 16: GetGdiCompatibleMetrics(emSize, pixelsPerDip, transform, fontMetrics)
        // — the design-unit answer the base `GetMetrics` gives; the GDI
        // rounding the parameters select is not required for WIE's callers.
        16 => {
            let Some(metrics) = face.metrics() else {
                return ctx.finish(E_FAIL);
            };
            finish_struct(ctx, 4, &metrics.to_bytes())
        }
        // 17: GetGdiCompatibleGlyphMetrics(emSize, pixelsPerDip, transform,
        //     useGdiNatural, glyphIndices, glyphCount, glyphMetrics, isSideways)
        // — the design-unit rows `GetDesignGlyphMetrics` gives (Qt's
        // `recalcAdvances` calls this on the full-hinting path).
        17 => {
            let indices_ptr = arg(&mut *ctx.engine, 5)?;
            let glyph_count = read_u32_arg(ctx, 6)?;
            let metrics_ptr = arg(&mut *ctx.engine, 7)?;
            if indices_ptr == 0 || metrics_ptr == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(font) = face.font() else {
                return ctx.finish(E_FAIL);
            };
            let ppem = pixels_per_em(ctx)?;
            let count = usize::try_from(glyph_count).unwrap_or(0);
            let mut out = glyph_metrics_rows(ctx, &font, indices_ptr, count)?;
            round_advances_to_pixels(&mut out, font.units_per_em().unwrap_or(1000.0), ppem);
            write_bytes(&mut *ctx.engine, metrics_ptr, &out)?;
            ctx.finish(S_OK)
        }
        // ── IDWriteFontFace1 ───────────────────────────────────────────────
        // 18: GetMetrics(metrics) — see the font slot 14 twin.
        18 => {
            let Some(metrics) = face.metrics1_bytes() else {
                return ctx.finish(E_FAIL);
            };
            finish_struct(ctx, 1, &metrics)
        }
        // 19: GetGdiCompatibleMetrics(emSize, pixelsPerDip, transform, metrics) —
        // the Face1 twin of slot 16, with the 48-byte `DWRITE_FONT_METRICS1`
        // the v1 interface declares.
        19 => {
            let Some(metrics) = face.metrics1_bytes() else {
                return ctx.finish(E_FAIL);
            };
            finish_struct(ctx, 4, &metrics)
        }
        // 20: GetCaretMetrics(caretMetrics) — slope/offset values the
        // rasterizer lane does not consume; the zero record is "vertical".
        20 => finish_struct(ctx, 1, &[0u8; 6]),
        // 21: GetUnicodeRanges(maxRangeCount, ranges, actualRangeCount)
        21 => finish_unicode_ranges(ctx, &face.unicode_ranges()),
        // 22: IsMonospacedFont()
        22 => ctx.finish(0),
        // 23: GetDesignGlyphAdvances(glyphCount, glyphIndices, glyphAdvances, isSideways)
        23 => glyph_advances(ctx, &face, 1, None),
        // 24: GetGdiCompatibleGlyphAdvances(emSize, pixelsPerDip, transform,
        //     useGdiNatural, isSideways, glyphCount, glyphIndices, glyphAdvances)
        24 => {
            let ppem = pixels_per_em(ctx)?;
            glyph_advances(ctx, &face, 6, Some(ppem))
        }
        // 25: GetKerningPairAdjustments(...)
        25 => ctx.finish(E_NOTIMPL),
        // 26: HasKerningPairs()
        26 => ctx.finish(0),
        // 27: GetRecommendedRenderingMode(...)
        27 => ctx.finish(E_NOTIMPL),
        // 28: GetVerticalGlyphVariants(...)
        28 => ctx.finish(E_NOTIMPL),
        // 29: HasVerticalGlyphVariants()
        29 => ctx.finish(0),
        // ── IDWriteFontFace2 ───────────────────────────────────────────────
        // 30: IsColorFont()
        30 => ctx.finish(0),
        // 31: GetColorPaletteCount()
        31 => ctx.finish(0),
        // 32: GetPaletteEntryCount()
        32 => ctx.finish(0),
        // 33: GetPaletteEntries(...)
        33 => ctx.finish(E_NOTIMPL),
        // 34: GetRecommendedRenderingMode(...) — the v2 overload.
        34 => ctx.finish(E_NOTIMPL),
        // ── IDWriteFontFace3 ───────────────────────────────────────────────
        // 35: GetFontFaceReference(ppFaceReference)
        35 => not_implemented(ctx, 1),
        // 36: GetPanose(panose)
        36 => finish_struct(ctx, 1, &[0u8; 10]),
        // 37: GetWeight()
        37 => ctx.finish(u64::from(face.axes.weight)),
        // 38: GetStretch()
        38 => ctx.finish(u64::from(face.axes.stretch)),
        // 39: GetStyle()
        39 => ctx.finish(u64::from(face.axes.style)),
        // 40: GetFamilyNames(ppNames)
        40 => {
            let name = face.family.clone();
            finish_object(
                ctx,
                1,
                HostComIface::DWriteLocalizedStrings,
                LOCALIZED_STRINGS_SLOTS,
                ObjectRecord::LocalizedStrings(LocalizedStringsRecord::single(name)),
            )
        }
        // 41: GetFaceNames(ppNames)
        41 => {
            let name = face
                .post_script_name()
                .unwrap_or_else(|| face.family.clone());
            finish_object(
                ctx,
                1,
                HostComIface::DWriteLocalizedStrings,
                LOCALIZED_STRINGS_SLOTS,
                ObjectRecord::LocalizedStrings(LocalizedStringsRecord::single(name)),
            )
        }
        // 42: GetInformationalStrings(id, ppStrings, exists)
        42 => finish_informational_strings(ctx, &face),
        // 43: HasCharacter(unicodeValue, exists)
        43 => {
            let codepoint = read_u32_arg(ctx, 1)?;
            let exists_out = arg(&mut *ctx.engine, 2)?;
            if exists_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let present = char::from_u32(codepoint)
                .and_then(|ch| face.font().map(|font| font.glyph_id(ch)))
                .is_some_and(|glyph| glyph.0 != NOTDEF_GLYPH);
            write_u32(&mut *ctx.engine, exists_out, u32::from(present))?;
            ctx.finish(S_OK)
        }
        // 44: GetRecommendedRenderingMode(emSize, dpiX, dpiY, transform,
        //     isSideways, threshold, measuringMode, params, ppMode, ppGridFit)
        44 => {
            let mode = match read_u32_arg(ctx, 7)? {
                MEASURING_MODE_GDI_CLASSIC => RENDERING_MODE_GDI_CLASSIC,
                MEASURING_MODE_GDI_NATURAL => RENDERING_MODE_GDI_NATURAL,
                _ => RENDERING_MODE_NATURAL_SYMMETRIC,
            };
            let grid_fit = arg(&mut *ctx.engine, 10)?;
            if grid_fit != 0 {
                write_u32(&mut *ctx.engine, grid_fit, GRID_FIT_MODE_DISABLED)?;
            }
            finish_u32(ctx, 9, mode)
        }
        // 45: IsCharacterLocal(unicodeValue)
        45 => ctx.finish(1),
        // 46: IsGlyphLocal(glyphId)
        46 => ctx.finish(1),
        // 47: AreCharactersLocal(text, textLength, queueWaitMode, isLocal)
        // 48: AreGlyphsLocal(glyphs, count, enqueueIfNot, isLocal)
        47 | 48 => {
            let local_out = arg(&mut *ctx.engine, 4)?;
            if local_out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(&mut *ctx.engine, local_out, 1)?;
            ctx.finish(S_OK)
        }
        // ── IDWriteFontFace4 ───────────────────────────────────────────────
        // Overload order here follows the current Windows SDK / mingw-w64
        // headers (4-arg first, no-arg second) — NOT the older SDK copy under
        // real_exes/msvc, which has them swapped. The guest's observed calls
        // (no-arg at slot 50, GetFontResource at 56) pin this order.
        // 49: GetGlyphImageFormats(glyph, pixelsPerEmSize, availableFormats,
        // formats)
        49 => finish_u32(ctx, 4, GLYPH_IMAGE_FORMATS_OUTLINE),
        // 50: GetGlyphImageFormats() — the outline formats only, no color.
        50 => ctx.finish(u64::from(GLYPH_IMAGE_FORMATS_OUTLINE)),
        // 51: GetGlyphImageData(...) — no color-bitmap formats to serve.
        51 => ctx.finish(E_NOTIMPL),
        // 52: ReleaseGlyphImageData(context)
        52 => ctx.finish(S_OK),
        // ── IDWriteFontFace5 ───────────────────────────────────────────────
        // 53: GetFontAxisValueCount() — the faces WIE serves expose no
        // variation axes.
        53 => ctx.finish(0),
        // 54: GetFontAxisValues(values, valueCount) — a count of zero means
        // nothing to fill.
        54 => ctx.finish(S_OK),
        // 55: HasVariations()
        55 => ctx.finish(0),
        // 56: GetFontResource(ppResource)
        56 => not_implemented(ctx, 1),
        // 57: Equals(fontFace)
        57 => {
            let other = arg(&mut *ctx.engine, 1)?;
            let equal = matches!(
                ctx.state.dwrite().record(other),
                Some(ObjectRecord::Face(other)) if face.same(other)
            );
            ctx.finish(u64::from(equal))
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── IDWriteGdiInterop (8 slots) ────────────────────────────────────────────

/// `IDWriteGdiInterop`.
///
/// The bridge a DirectWrite-side caller uses to move between `LOGFONTW`s and
/// font objects, and to lift a DC's selected font into a font face. WIE has no
/// real GDI-to-DirectWrite conversion, so both directions go through the same
/// `family` + axes identity the whole module serves from.
fn dispatch_gdi_interop(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    match slot {
        // 3: CreateFontFromLOGFONT(logfont, ppFont)
        3 => {
            let logfont = arg(&mut *ctx.engine, 1)?;
            if logfont == 0 {
                return ctx.finish(E_POINTER);
            }
            let record = font_record_from_logfont(ctx, logfont)?;
            finish_object(
                ctx,
                2,
                HostComIface::DWriteFont,
                FONT_SLOTS,
                ObjectRecord::Font(record),
            )
        }
        // 4: ConvertFontToLOGFONT(font, logfont, isSystemFont)
        4 => {
            let font_object = arg(&mut *ctx.engine, 1)?;
            let font_out = arg(&mut *ctx.engine, 2)?;
            let system_out = arg(&mut *ctx.engine, 3)?;
            if font_out == 0 || system_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(font) = ctx.state.dwrite().font(font_object).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            write_logfont(
                ctx,
                font_out,
                &font.family,
                font.axes.weight,
                font.axes.style,
            )?;
            write_u32(&mut *ctx.engine, system_out, 1)?;
            ctx.finish(S_OK)
        }
        // 5: ConvertFontFaceToLOGFONT(fontFace, logfont)
        5 => {
            let face_object = arg(&mut *ctx.engine, 1)?;
            let logfont_out = arg(&mut *ctx.engine, 2)?;
            if logfont_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(face) = ctx.state.dwrite().face(face_object).cloned() else {
                return ctx.finish(E_INVALIDARG);
            };
            write_logfont(
                ctx,
                logfont_out,
                &face.family,
                face.axes.weight,
                face.axes.style,
            )?;
            ctx.finish(S_OK)
        }
        // 6: CreateFontFaceFromHdc(hdc, ppFontFace)
        6 => {
            let hdc = arg(&mut *ctx.engine, 1)?;
            let Some(record) = face_record_from_dc(ctx.state, hdc) else {
                return ctx.finish(E_FAIL);
            };
            finish_object(
                ctx,
                2,
                HostComIface::DWriteFontFace,
                FONT_FACE_SLOTS,
                ObjectRecord::Face(record),
            )
        }
        // 7: CreateBitmapRenderTarget(hdc, width, height, ppTarget)
        7 => not_implemented(ctx, 4),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Read the face name, weight and italic flag out of a guest `LOGFONTW`.
fn logfont_face_axes(ctx: &mut HandlerContext<'_>, logfont: u64) -> Result<(String, FaceAxes)> {
    let name_ptr = logfont.saturating_add(LOGFONTW_FACENAME as u64);
    let name = read_utf16_arg(ctx, name_ptr, LF_FACESIZE as u32)?;
    let weight_raw = crate::guest_memory::read_u32(
        &mut *ctx.engine,
        logfont.saturating_add(LOGFONTW_WEIGHT as u64),
    )?;
    let italic = crate::guest_memory::read_u8(
        &mut *ctx.engine,
        logfont.saturating_add(LOGFONTW_ITALIC as u64),
    )?;
    // `FW_DONTCARE` (0) means "let the family's default speak", which for a
    // `LOGFONTW` bridge is the regular weight.
    let weight = match weight_raw {
        0 => FONT_WEIGHT_NORMAL,
        other => other.min(999),
    };
    let style = if italic != 0 {
        FONT_STYLE_ITALIC
    } else {
        FONT_STYLE_NORMAL
    };
    Ok((
        pick(name, DEFAULT_FAMILY),
        FaceAxes {
            weight,
            style,
            stretch: FONT_STRETCH_MEDIUM,
        },
    ))
}

/// The `IDWriteFont` a guest `LOGFONTW` names, resolving like any family
/// lookup (unknown names fall back to the database's generic sans-serif).
fn font_record_from_logfont(ctx: &mut HandlerContext<'_>, logfont: u64) -> Result<FontFaceRecord> {
    let (family, axes) = logfont_face_axes(ctx, logfont)?;
    Ok(FontFaceRecord {
        axes: best_system_axes(&family, axes),
        custom: None,
        family,
    })
}

/// Write a 92-byte `LOGFONTW` describing `family` at `weight`/`style`.
///
/// `lfHeight` stays 0 — the caller (`ConvertFontToLOGFONT`'s Qt consumer)
/// overwrites it with its own pixel size — and the remaining precision and
/// quality bytes carry DirectWrite's defaults.
fn write_logfont(
    ctx: &mut HandlerContext<'_>,
    address: u64,
    family: &str,
    weight: u32,
    style: u32,
) -> Result<()> {
    let mut logfont = vec![0u8; LOGFONTW_SIZE];
    logfont
        .get_mut(LOGFONTW_WEIGHT..LOGFONTW_WEIGHT + 4)
        .context("LOGFONTW weight slot")?
        .copy_from_slice(&weight.to_le_bytes());
    if style != FONT_STYLE_NORMAL {
        *logfont
            .get_mut(LOGFONTW_ITALIC)
            .context("LOGFONTW italic slot")? = 1;
    }
    *logfont
        .get_mut(LOGFONTW_CHARSET)
        .context("LOGFONTW charset slot")? = DEFAULT_CHARSET;
    let mut units = family
        .encode_utf16()
        .take(LF_FACESIZE.saturating_sub(1))
        .collect::<Vec<u16>>();
    units.push(0);
    for (offset, unit) in units.iter().enumerate() {
        let at = LOGFONTW_FACENAME + offset * 2;
        logfont
            .get_mut(at..at + 2)
            .context("LOGFONTW face-name slot")?
            .copy_from_slice(&unit.to_le_bytes());
    }
    write_bytes(&mut *ctx.engine, address, &logfont)
}

/// The face the DC's selected GDI font names, or `None` when the DC has no
/// font selected (which is what a caller whose GDI setup failed must see).
fn face_record_from_dc(state: &crate::WinApiState, hdc: u64) -> Option<FontFaceRecord> {
    use crate::handles::Hdc;
    let gdi = state.try_gdi_state()?;
    let font = gdi
        .find_dc(Hdc::from(hdc))
        .and_then(|dc| dc.selected_font)
        .and_then(|handle| gdi.find_font(handle))?;
    Some(FontFaceRecord {
        family: font.family.clone(),
        axes: FaceAxes {
            weight: u32::from(font.weight),
            style: if font.italic {
                FONT_STYLE_ITALIC
            } else {
                FONT_STYLE_NORMAL
            },
            stretch: FONT_STRETCH_MEDIUM,
        },
        custom: None,
    })
}

// ── IDWriteFontList (10 slots) ─────────────────────────────────────────────

/// `IDWriteFontList`.
fn dispatch_font_list(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    match slot {
        // 3: GetFontCollection(ppCollection)
        3 => {
            let collection = ctx
                .state
                .dwrite()
                .list(this)
                .map_or(0, |record| record.collection);
            let out = arg(&mut *ctx.engine, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            if collection == 0 {
                return finish_object_failed(ctx, out);
            }
            ctx.state.dwrite().add_ref(collection);
            write_u64(&mut *ctx.engine, out, collection)?;
            ctx.finish(S_OK)
        }
        // 4: GetFontCount()
        4 => {
            let count = ctx.state.dwrite().list(this).map_or(0, |record| {
                u32::try_from(record.fonts.len()).unwrap_or(u32::MAX)
            });
            ctx.finish(u64::from(count))
        }
        // 5: GetFont(index, ppFont)
        5 | 7 => {
            let index = read_u32_arg(ctx, 1)?;
            let font = {
                let state = ctx.state.dwrite();
                state
                    .list(this)
                    .and_then(|record| {
                        record
                            .fonts
                            .get(usize::try_from(index).unwrap_or(usize::MAX))
                    })
                    .cloned()
            };
            let Some(font) = font else {
                return ctx.finish(E_INVALIDARG);
            };
            finish_object(
                ctx,
                2,
                HostComIface::DWriteFont,
                FONT_SLOTS,
                ObjectRecord::Font(font),
            )
        }
        // 6: GetFontLocality()
        6 => ctx.finish(u64::from(DWRITE_LOCALITY_LOCAL)),
        // 8: GetFontFaceReference(ppFaceReference)
        8 => not_implemented(ctx, 2),
        // 9: GetFontSet(ppFontSet)
        9 => not_implemented(ctx, 1),
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── the formatting slots shared by format and layout (3..=27) ──────────────

/// Apply `change` to the text format behind `this` — a text format, or the
/// format a text layout embeds — and drop a layout's cached measurement.
fn with_format(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    change: impl FnOnce(&mut TextFormatRecord),
) -> Result<WinApiHandlerResult> {
    let changed = {
        let state = ctx.state.dwrite();
        match state.text_format_mut(this) {
            Some(record) => {
                change(record);
                true
            }
            None => false,
        }
    };
    if !changed {
        return ctx.finish(E_INVALIDARG);
    }
    if let Some(layout) = ctx.state.dwrite().layout_mut(this) {
        layout.invalidate();
    }
    ctx.finish(S_OK)
}

/// The value one `Get*` formatting getter reads out of the shared record.
fn format_value<T>(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    pick: impl FnOnce(&TextFormatRecord) -> T,
) -> Option<T> {
    ctx.state.dwrite().text_format(this).map(pick)
}

/// Handle one formatting slot (`3..=27`).
///
/// `Ok(None)` means "not a formatting slot"; `IDWriteTextLayout` inherits
/// exactly these methods from `IDWriteTextFormat`, so both interfaces share
/// this table rather than keeping two copies that could disagree.
fn format_slot(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<Option<WinApiHandlerResult>> {
    let result: Result<WinApiHandlerResult> = match slot {
        // 3: SetTextAlignment(alignment)
        3 => {
            let alignment = read_u32_arg(ctx, 1)?;
            if alignment > 3 {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            }
            with_format(ctx, this, |record| record.text_alignment = alignment)
        }
        // 4: SetParagraphAlignment(alignment)
        4 => {
            let alignment = read_u32_arg(ctx, 1)?;
            if alignment > 2 {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            }
            with_format(ctx, this, |record| record.paragraph_alignment = alignment)
        }
        // 5: SetWordWrapping(wrapping)
        5 => {
            let wrapping = read_u32_arg(ctx, 1)?;
            if wrapping > 4 {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            }
            with_format(ctx, this, |record| record.word_wrapping = wrapping)
        }
        // 6: SetReadingDirection(direction)
        6 => {
            let direction = read_u32_arg(ctx, 1)?;
            if direction > 3 {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            }
            with_format(ctx, this, |record| record.reading_direction = direction)
        }
        // 7: SetFlowDirection(direction)
        7 => {
            let direction = read_u32_arg(ctx, 1)?;
            if direction > 3 {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            }
            with_format(ctx, this, |record| record.flow_direction = direction)
        }
        // 8: SetIncrementalTabStop(tabStop)
        8 => {
            let stop = read_f32_arg(ctx, 1)?;
            with_format(ctx, this, |record| record.incremental_tab_stop = stop)
        }
        // 9: SetTrimming(trimmingOptions) — the layout keeps no trimming sign,
        // so nothing repeats; rejecting a NULL options pointer is the whole
        // contract that remains.
        9 => {
            let options = arg(&mut *ctx.engine, 1)?;
            if options == 0 {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            }
            ctx.finish(S_OK)
        }
        // 10: SetLineSpacing(method, spacing, baseline)
        10 => {
            let method = read_u32_arg(ctx, 1)?;
            let spacing = read_f32_arg(ctx, 2)?;
            let baseline = read_f32_arg(ctx, 3)?;
            if method > LINE_SPACING_PROPORTIONAL {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            }
            with_format(ctx, this, |record| {
                record.line_spacing_method = method;
                record.line_spacing = spacing;
                record.line_baseline = baseline.max(0.0);
            })
        }
        // 11: GetTextAlignment()
        11 => {
            let value = format_value(ctx, this, |record| record.text_alignment).unwrap_or(0);
            ctx.finish(u64::from(value))
        }
        // 12: GetParagraphAlignment()
        12 => {
            let value = format_value(ctx, this, |record| record.paragraph_alignment).unwrap_or(0);
            ctx.finish(u64::from(value))
        }
        // 13: GetWordWrapping()
        13 => {
            let value = format_value(ctx, this, |record| record.word_wrapping)
                .unwrap_or(WORD_WRAPPING_NO_WRAP);
            ctx.finish(u64::from(value))
        }
        // 14: GetReadingDirection()
        14 => {
            let value = format_value(ctx, this, |record| record.reading_direction).unwrap_or(0);
            ctx.finish(u64::from(value))
        }
        // 15: GetFlowDirection()
        15 => {
            let value = format_value(ctx, this, |record| record.flow_direction).unwrap_or(0);
            ctx.finish(u64::from(value))
        }
        // 16: GetIncrementalTabStop()
        16 => {
            let value =
                format_value(ctx, this, |record| record.incremental_tab_stop).unwrap_or(0.0);
            finish_f32(ctx, value)
        }
        // 17: GetTrimming(trimmingOptions) — `DWRITE_TRIMMING` is
        // `{ granularity, delimiter, delimiterCount }`, three dwords of "none".
        17 => finish_struct(ctx, 1, &FieldBytes::default().u32(0).u32(0).u32(0).take()),
        // 18: GetLineSpacing(method, spacing, baseline)
        18 => {
            let method_out = arg(&mut *ctx.engine, 1)?;
            let spacing_out = arg(&mut *ctx.engine, 2)?;
            let baseline_out = arg(&mut *ctx.engine, 3)?;
            if method_out == 0 || spacing_out == 0 || baseline_out == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            let record = {
                let state = ctx.state.dwrite();
                state.text_format(this).map(|record| {
                    (
                        record.line_spacing_method,
                        record.line_spacing,
                        record.line_baseline,
                        record.font_size,
                    )
                })
            };
            let Some((method, spacing, baseline, font_size)) = record else {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            };
            // An unset baseline follows the font's own ascent, which is what
            // DirectWrite reports for a format created without a custom one.
            let resolved = if baseline > 0.0 {
                baseline
            } else {
                font_size * FALLBACK_ASCENT_RATIO
            };
            write_u32(&mut *ctx.engine, method_out, method)?;
            write_bytes(&mut *ctx.engine, spacing_out, &spacing.to_le_bytes())?;
            write_bytes(&mut *ctx.engine, baseline_out, &resolved.to_le_bytes())?;
            ctx.finish(S_OK)
        }
        // 19: GetFontCollection(ppCollection)
        19 => {
            let collection = format_value(ctx, this, |record| record.collection).unwrap_or(0);
            let out = arg(&mut *ctx.engine, 1)?;
            if out == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            if collection == 0 {
                return Ok(Some(finish_object_failed(ctx, out)?));
            }
            ctx.state.dwrite().add_ref(collection);
            write_u64(&mut *ctx.engine, out, collection)?;
            ctx.finish(S_OK)
        }
        // 20: GetFontFamilyNameLength()
        20 => {
            let length = format_value(ctx, this, |record| {
                u32::try_from(wide_length(&record.family)).unwrap_or(u32::MAX)
            })
            .unwrap_or(0);
            ctx.finish(u64::from(length))
        }
        // 21: GetFontFamilyName(name, nameSize)
        21 => {
            let family =
                format_value(ctx, this, |record| record.family.clone()).unwrap_or_default();
            write_wide_out(ctx, 1, 2, &family)
        }
        // 22: GetFontWeight()
        22 => {
            let value = format_value(ctx, this, |record| record.axes.weight).unwrap_or(0);
            ctx.finish(u64::from(value))
        }
        // 23: GetFontStyle()
        23 => {
            let value = format_value(ctx, this, |record| record.axes.style).unwrap_or(0);
            ctx.finish(u64::from(value))
        }
        // 24: GetFontStretch()
        24 => {
            let value = format_value(ctx, this, |record| record.axes.stretch).unwrap_or(0);
            ctx.finish(u64::from(value))
        }
        // 25: GetFontSize()
        25 => {
            let value = format_value(ctx, this, |record| record.font_size).unwrap_or(0.0);
            finish_f32(ctx, value)
        }
        // 26: GetLocaleNameLength()
        26 => {
            let length = format_value(ctx, this, |record| {
                u32::try_from(wide_length(&record.locale)).unwrap_or(u32::MAX)
            })
            .unwrap_or(0);
            ctx.finish(u64::from(length))
        }
        // 27: GetLocaleName(name, nameSize)
        27 => {
            let locale =
                format_value(ctx, this, |record| record.locale.clone()).unwrap_or_default();
            write_wide_out(ctx, 1, 2, &locale)
        }
        _ => return Ok(None),
    };
    Ok(Some(result?))
}

/// Copy `text` into the `WCHAR` buffer at argument `buffer_index`, whose
/// capacity is the `UINT32` at `size_index`.
///
/// DirectWrite's name getters answer `HRESULT`, and a buffer shorter than
/// [`wide_length`]`+ 1` is `E_NOT_SUFFICIENT_BUFFER` — the code a guest's
/// "ask for the length, allocate, ask again" loop is written against.
fn write_wide_out(
    ctx: &mut HandlerContext<'_>,
    buffer_index: usize,
    size_index: usize,
    text: &str,
) -> Result<WinApiHandlerResult> {
    let buffer = arg(&mut *ctx.engine, buffer_index)?;
    let size = read_u32_arg(ctx, size_index)?;
    if buffer == 0 {
        return ctx.finish(E_POINTER);
    }
    let capacity = usize::try_from(size).unwrap_or(0);
    if capacity < wide_length(text).saturating_add(1) {
        return ctx.finish(E_NOT_SUFFICIENT_BUFFER);
    }
    write_utf16_c_string(&mut *ctx.engine, buffer, capacity, text)?;
    ctx.finish(S_OK)
}

/// A string's UTF-16 unit count, without the terminator.
fn wide_length(text: &str) -> usize {
    text.encode_utf16().count()
}

// ── IDWriteTextFormat (36 slots) ───────────────────────────────────────────

/// `IDWriteTextFormat`.
fn dispatch_text_format(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    if let Some(result) = format_slot(ctx, this, slot)? {
        return Ok(result);
    }
    match slot {
        // ── IDWriteTextFormat1 ─────────────────────────────────────────────
        // 28, 30, 32: SetVerticalGlyphOrientation / SetLastLineWrapping /
        // SetOpticalAlignment — the defaults the getters below report are what
        // a horizontal layout uses either way.
        28 | 30 | 32 => ctx.finish(S_OK),
        // 29, 31, 33: their getters; the last line wraps by default.
        29 | 33 => ctx.finish(0),
        31 => ctx.finish(1),
        // 34: SetFontFallback(fallback)
        34 => {
            let object = arg(&mut *ctx.engine, 1)?;
            let mappings = match ctx.state.dwrite().record(object) {
                Some(ObjectRecord::FontFallback(mappings)) => Arc::clone(mappings),
                _ if object == 0 => Arc::default(),
                _ => return ctx.finish(E_INVALIDARG),
            };
            with_format(ctx, this, |record| record.fallback = mappings)
        }
        // 35: GetFontFallback(ppFallback)
        35 => {
            let mappings =
                format_value(ctx, this, |record| Arc::clone(&record.fallback)).unwrap_or_default();
            finish_object(
                ctx,
                1,
                HostComIface::DWriteFontFallback,
                fallback::FONT_FALLBACK_SLOTS,
                ObjectRecord::FontFallback(mappings),
            )
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── IDWriteTextLayout (67 slots) ───────────────────────────────────────────

/// `IDWriteTextLayout`.
fn dispatch_text_layout(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    // Ahead of every register read: on a re-entry they belong to the callee.
    if slot == 58 {
        return text_draw::layout_draw(ctx);
    }
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    if let Some(result) = format_slot(ctx, this, slot)? {
        return Ok(result);
    }
    match slot {
        // 28: SetMaxWidth(maxWidth)
        28 => {
            let width = read_f32_arg(ctx, 1)?;
            with_layout(ctx, this, |layout| {
                layout.max_width = width;
                layout.invalidate();
            })
        }
        // 29: SetMaxHeight(maxHeight)
        29 => {
            let height = read_f32_arg(ctx, 1)?;
            with_layout(ctx, this, |layout| {
                layout.max_height = height;
                layout.invalidate();
            })
        }
        // 30..=41: the ranged setters.
        30..=41 => layout_set_range(ctx, this, slot),
        // 42: GetMaxWidth()
        42 => {
            let width = layout_value(ctx, this, |layout| layout.max_width).unwrap_or(0.0);
            finish_f32(ctx, bounded(width))
        }
        // 43: GetMaxHeight()
        43 => {
            let height = layout_value(ctx, this, |layout| layout.max_height).unwrap_or(0.0);
            finish_f32(ctx, bounded(height))
        }
        // 44..=57: the getters at a text position.
        44..=57 => layout_get_at(ctx, this, slot),
        // 59: GetLineMetrics(lineMetrics, maxLineCount, actualLineCount)
        59 => {
            let buffer = arg(&mut *ctx.engine, 1)?;
            let max_count = read_u32_arg(ctx, 2)?;
            let actual_out = arg(&mut *ctx.engine, 3)?;
            if actual_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(laid) = laid_out(ctx, this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let available = usize::try_from(max_count).unwrap_or(0);
            let mut bytes = Vec::new();
            let mut written = 0usize;
            if buffer != 0 {
                for line in laid.lines.iter().take(available) {
                    bytes.extend_from_slice(&line_metrics_bytes(&laid, line));
                    written += 1;
                }
                write_bytes(&mut *ctx.engine, buffer, &bytes)?;
            }
            write_u32(
                &mut *ctx.engine,
                actual_out,
                u32::try_from(written).unwrap_or(u32::MAX),
            )?;
            ctx.finish(if written < laid.lines.len() {
                E_NOT_SUFFICIENT_BUFFER
            } else {
                S_OK
            })
        }
        // 60: GetMetrics(textMetrics)
        60 => {
            let Some(laid) = laid_out(ctx, this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let (layout_width, layout_height) =
                layout_value(ctx, this, |layout| (layout.max_width, layout.max_height))
                    .unwrap_or((0.0, 0.0));
            let width = if layout_width > 0.0 && layout_width.is_finite() {
                layout_width
            } else {
                laid.width
            };
            let height = if layout_height > 0.0 && layout_height.is_finite() {
                layout_height
            } else {
                laid.height()
            };
            let bytes = text_metrics_bytes(&laid, width, height);
            finish_struct(ctx, 1, &bytes)
        }
        // 61: GetOverhangMetrics(overhangs) — the layout box clips, so nothing
        // overhangs it.
        61 => finish_struct(ctx, 1, &[0u8; 16]),
        // 62: GetClusterMetrics(clusterMetrics, maxClusterCount, actualClusterCount)
        62 => {
            let actual_out = arg(&mut *ctx.engine, 3)?;
            if actual_out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(&mut *ctx.engine, actual_out, 0)?;
            ctx.finish(S_OK)
        }
        // 63: DetermineMinWidth(minWidth) — the narrowest box that avoids an
        // emergency break is the widest single character.
        63 => {
            let Some(advances) = layout_value(ctx, this, char_advances) else {
                return ctx.finish(E_INVALIDARG);
            };
            let widest = advances.iter().map(|cell| cell.2).fold(0.0_f32, f32::max);
            finish_struct(ctx, 1, &widest.to_le_bytes())
        }
        // 64: HitTestPoint(pointX, pointY, isTrailingHit, isInside, hitTestMetrics)
        64 => hit_test_point(ctx, this),
        // 65: HitTestTextPosition(textPosition, isTrailingHit, pointX, pointY, hitTestMetrics)
        65 => hit_test_text_position(ctx, this),
        // 66: HitTestTextRange(...) — the range form needs the cluster map WIE
        // does not build; reporting zero ranges is the "no information" answer.
        66 => {
            let actual_out = arg(&mut *ctx.engine, 7)?;
            if actual_out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(&mut *ctx.engine, actual_out, 0)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDWriteTextLayout` slots 30..=41: `Set*(value, DWRITE_TEXT_RANGE)`. The
/// range is an 8-byte struct, so it rides one register: start, then length.
fn layout_set_range(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let range = arg(&mut *ctx.engine, 2)?;
    let start = usize::try_from(range & u64::from(u32::MAX)).unwrap_or(usize::MAX);
    let length = usize::try_from(range >> 32).unwrap_or(usize::MAX);
    let restyle = |ctx: &mut HandlerContext<'_>, change: &dyn Fn(&mut TextFormatRecord)| {
        with_layout(ctx, this, |layout| layout.restyle(start, length, change))
    };
    match slot {
        // 30: SetFontCollection(collection, range)
        30 => {
            let collection = arg(&mut *ctx.engine, 1)?;
            let faces = collection_faces(ctx, collection);
            restyle(ctx, &|format| {
                format.collection = collection;
                format.faces = Arc::clone(&faces);
            })
        }
        // 31, 41: SetFontFamilyName(name, range) / SetLocaleName(name, range)
        31 | 41 => {
            let address = arg(&mut *ctx.engine, 1)?;
            let name = read_utf16_arg(ctx, address, u32::MAX)?;
            if name.is_empty() {
                return ctx.finish(E_INVALIDARG);
            }
            restyle(ctx, &|format| {
                let field = if slot == 31 {
                    &mut format.family
                } else {
                    &mut format.locale
                };
                field.clone_from(&name);
            })
        }
        // 32, 33, 34: SetFontWeight / SetFontStyle / SetFontStretch(value, range)
        32..=34 => {
            let value = read_u32_arg(ctx, 1)?;
            let valid = match slot {
                32 => (1..=999).contains(&value),
                33 => value <= FONT_STYLE_ITALIC,
                _ => (1..=9).contains(&value),
            };
            if !valid {
                return ctx.finish(E_INVALIDARG);
            }
            restyle(ctx, &|format| match slot {
                32 => format.axes.weight = value,
                33 => format.axes.style = value,
                _ => format.axes.stretch = value,
            })
        }
        // 35: SetFontSize(size, range)
        35 => {
            let size = read_f32_arg(ctx, 1)?;
            if !size.is_finite() || size <= 0.0 {
                return ctx.finish(E_INVALIDARG);
            }
            restyle(ctx, &|format| format.font_size = size)
        }
        // 36, 37: SetUnderline / SetStrikethrough(value, range)
        36 | 37 => {
            let value = read_u32_arg(ctx, 1)? != 0;
            restyle(ctx, &|format| {
                if slot == 36 {
                    format.underline = value;
                } else {
                    format.strikethrough = value;
                }
            })
        }
        // 38, 39, 40: SetDrawingEffect / SetInlineObject / SetTypography.
        // shortcut: accepted and not kept, so `Draw` passes no effect and sets
        // no OpenType feature; keep them once a guest shows the difference.
        _ => ctx.finish(S_OK),
    }
}

/// `IDWriteTextLayout` slots 44..=57: `Get*(position, ..., textRange)`, all
/// `HRESULT`s with the value behind argument 2.
fn layout_get_at(ctx: &mut HandlerContext<'_>, this: u64, slot: u8) -> Result<WinApiHandlerResult> {
    let position = usize::try_from(read_u32_arg(ctx, 1)?).unwrap_or(usize::MAX);
    let found = layout_value(ctx, this, |layout| {
        let start = layout
            .spans
            .iter()
            .map(|span| span.end)
            .take_while(|end| *end <= position)
            .last()
            .unwrap_or(0);
        let end = layout
            .spans
            .iter()
            .map(|span| span.end)
            .find(|end| *end > position)
            .unwrap_or(layout.units.len());
        (layout.style_at(position).clone(), start, end)
    });
    let Some((format, start, end)) = found else {
        return ctx.finish(E_INVALIDARG);
    };
    // The names take a buffer and its size before the range.
    let range_index = if matches!(slot, 46 | 57) { 4 } else { 3 };
    let range = arg(&mut *ctx.engine, range_index)?;
    if range != 0 {
        let length = u32::try_from(end.saturating_sub(start)).unwrap_or(u32::MAX);
        write_u32(
            &mut *ctx.engine,
            range,
            u32::try_from(start).unwrap_or(u32::MAX),
        )?;
        write_u32(&mut *ctx.engine, range.saturating_add(4), length)?;
    }
    let units = |text: &str| u32::try_from(wide_length(text)).unwrap_or(u32::MAX);
    match slot {
        // 44: GetFontCollection
        44 => {
            let out = arg(&mut *ctx.engine, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            if format.collection == 0 {
                return finish_object_failed(ctx, out);
            }
            ctx.state.dwrite().add_ref(format.collection);
            write_u64(&mut *ctx.engine, out, format.collection)?;
            ctx.finish(S_OK)
        }
        // 45, 46: GetFontFamilyNameLength / GetFontFamilyName
        45 => finish_u32(ctx, 2, units(&format.family)),
        46 => write_wide_out(ctx, 2, 3, &format.family),
        // 47..=50: GetFontWeight / GetFontStyle / GetFontStretch / GetFontSize
        47 => finish_u32(ctx, 2, format.axes.weight),
        48 => finish_u32(ctx, 2, format.axes.style),
        49 => finish_u32(ctx, 2, format.axes.stretch),
        50 => finish_u32(ctx, 2, format.font_size.to_bits()),
        // 51, 52: GetUnderline / GetStrikethrough
        51 => finish_u32(ctx, 2, u32::from(format.underline)),
        52 => finish_u32(ctx, 2, u32::from(format.strikethrough)),
        // 53, 54, 55: GetDrawingEffect / GetInlineObject / GetTypography
        53..=55 => finish_struct(ctx, 2, &[0u8; 8]),
        // 56, 57: GetLocaleNameLength / GetLocaleName
        56 => finish_u32(ctx, 2, units(&format.locale)),
        _ => write_wide_out(ctx, 2, 3, &format.locale),
    }
}

/// `E_NOT_SUFFICIENT_BUFFER` — the `GetLineMetrics` truncation code.
const E_NOT_SUFFICIENT_BUFFER: u64 = 0x8007_007A;

/// Apply `change` to the layout behind `this`.
fn with_layout(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    change: impl FnOnce(&mut TextLayoutRecord),
) -> Result<WinApiHandlerResult> {
    let changed = {
        let state = ctx.state.dwrite();
        match state.layout_mut(this) {
            Some(layout) => {
                change(layout);
                true
            }
            None => false,
        }
    };
    if changed {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// Read one value out of the layout behind `this`.
fn layout_value<T>(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    pick: impl FnOnce(&TextLayoutRecord) -> T,
) -> Option<T> {
    ctx.state.dwrite().layout(this).map(pick)
}

/// A layout's box dimension, with an unconstrained (`infinity`) box reported as
/// zero — which is what `GetMaxWidth`/`GetMaxHeight` answer for a layout created
/// without a bound.
fn bounded(value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

/// The layout behind `this`, measured (and cached on first use).
fn laid_out(ctx: &mut HandlerContext<'_>, this: u64) -> Option<LaidOut> {
    let measured = {
        let state = ctx.state.dwrite();
        let layout = state.layout(this)?;
        layout.measured.clone().unwrap_or_else(|| {
            measure(
                &layout.units,
                &layout.format,
                &layout.spans,
                layout.wrap_width(),
            )
        })
    };
    if let Some(layout) = ctx.state.dwrite().layout_mut(this)
        && layout.measured.is_none()
    {
        layout.measured = Some(measured.clone());
    }
    Some(measured)
}

/// `(unit start, unit length, advance)` for every character of `layout`.
///
/// The hit tests need the same advances the line breaker used, per character
/// rather than per line, so they walk this table instead of re-deriving widths
/// from the pattern of breaks.
fn char_advances(layout: &TextLayoutRecord) -> Vec<(usize, usize, f32)> {
    let fonts = style_fonts(&layout.format, &layout.spans);
    let mut cells = Vec::new();
    let mut index = 0usize;
    while let Some((ch, len)) = decode_next(&layout.units, index) {
        let font = fonts.iter().find(|font| index < font.end);
        cells.push((index, len, font.map_or(0.0, |font| font.advance(ch))));
        index = index.saturating_add(len);
    }
    cells
}

/// Encode one `DWRITE_LINE_METRICS` (24 bytes): length, trailing whitespace,
/// newline, height, baseline, `isTrimmed`.
fn line_metrics_bytes(laid: &LaidOut, line: &LaidLine) -> Vec<u8> {
    let length = u32::try_from(line.end.saturating_sub(line.start)).unwrap_or(u32::MAX);
    let trailing = u32::try_from(line.trailing_whitespace).unwrap_or(u32::MAX);
    FieldBytes::default()
        .u32(length)
        .u32(trailing)
        .u32(u32::from(u8::try_from(line.newline).unwrap_or(u8::MAX)))
        .f32(laid.line_height)
        .f32(laid.ascent)
        .u32(0)
        .take()
}

/// Encode `DWRITE_TEXT_METRICS` (36 bytes).
fn text_metrics_bytes(laid: &LaidOut, layout_width: f32, layout_height: f32) -> Vec<u8> {
    FieldBytes::default()
        .f32(0.0)
        .f32(0.0)
        .f32(laid.width)
        .f32(laid.width_including_trailing)
        .f32(laid.height())
        .f32(layout_width)
        .f32(layout_height)
        .u32(1)
        .u32(u32::try_from(laid.lines.len()).unwrap_or(u32::MAX))
        .take()
}

/// Encode one `DWRITE_HIT_TEST_METRICS` (36 bytes).
fn hit_metrics_bytes(
    position: u32,
    length: u32,
    left: f32,
    top: f32,
    width: f32,
    height: f32,
) -> Vec<u8> {
    FieldBytes::default()
        .u32(position)
        .u32(length)
        .f32(left)
        .f32(top)
        .f32(width)
        .f32(height)
        .u32(0)
        .u32(u32::from(length > 0))
        .u32(0)
        .take()
}

/// Line index and top, for a y coordinate inside the layout box.
fn line_at(laid: &LaidOut, y: f32) -> (usize, f32) {
    if laid.line_height <= 0.0 {
        return (0, 0.0);
    }
    let raw = (y / laid.line_height).floor();
    let index = if raw < 0.0 {
        0
    } else {
        usize::try_from(raw as i64).unwrap_or(0)
    };
    let index = index.min(laid.lines.len().saturating_sub(1));
    (index, index as f32 * laid.line_height)
}

/// The `(unit, len, advance)` cells covering the unit range `start..end`.
fn line_cells(
    advances: &[(usize, usize, f32)],
    start: usize,
    end: usize,
) -> impl Iterator<Item = &(usize, usize, f32)> {
    advances
        .iter()
        .filter(move |cell| cell.0 >= start && cell.0 < end)
}

/// `IDWriteTextLayout::HitTestPoint`.
fn hit_test_point(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let x = read_f32_arg(ctx, 1)?;
    let y = read_f32_arg(ctx, 2)?;
    let trailing_out = arg(&mut *ctx.engine, 3)?;
    let inside_out = arg(&mut *ctx.engine, 4)?;
    let metrics_out = arg(&mut *ctx.engine, 5)?;
    if trailing_out == 0 || inside_out == 0 || metrics_out == 0 {
        return ctx.finish(E_POINTER);
    }
    let Some((laid, units, advances)) = layout_snapshot(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let (line_index, top) = line_at(&laid, y);
    let line = laid.lines.get(line_index).copied().unwrap_or_default();
    let mut position = line.end.saturating_sub(line.newline);
    let mut trailing = true;
    let mut left = 0.0_f32;
    let mut width = 0.0_f32;
    let mut glyph_length = 0usize;
    let mut cursor = 0.0_f32;
    for cell in line_cells(&advances, line.start, line.end) {
        if is_line_break(decode_next(&units, cell.0).map_or(' ', |decoded| decoded.0)) {
            break;
        }
        if x < cursor + cell.2 * 0.5 {
            position = cell.0;
            trailing = false;
            left = cursor;
            width = cell.2;
            glyph_length = cell.1;
            break;
        }
        cursor += cell.2;
        position = cell.0.saturating_add(cell.1);
        left = cursor;
        width = 0.0;
        glyph_length = 0;
    }
    let inside = x >= 0.0 && y >= 0.0 && x <= laid.width_including_trailing && y <= laid.height();
    write_u32(&mut *ctx.engine, trailing_out, u32::from(trailing))?;
    write_u32(&mut *ctx.engine, inside_out, u32::from(inside))?;
    let metrics = hit_metrics_bytes(
        u32::try_from(position).unwrap_or(u32::MAX),
        u32::try_from(glyph_length).unwrap_or(u32::MAX),
        left,
        top,
        width,
        laid.line_height,
    );
    write_bytes(&mut *ctx.engine, metrics_out, &metrics)?;
    ctx.finish(S_OK)
}

/// `IDWriteTextLayout::HitTestTextPosition`.
fn hit_test_text_position(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let text_position = usize::try_from(read_u32_arg(ctx, 1)?).unwrap_or(usize::MAX);
    let trailing_hit = arg(&mut *ctx.engine, 2)? != 0;
    let point_x_out = arg(&mut *ctx.engine, 3)?;
    let point_y_out = arg(&mut *ctx.engine, 4)?;
    let metrics_out = arg(&mut *ctx.engine, 5)?;
    if point_x_out == 0 || point_y_out == 0 || metrics_out == 0 {
        return ctx.finish(E_POINTER);
    }
    let Some((laid, _, advances)) = layout_snapshot(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let line_index = laid.line_of(text_position);
    let line = laid.lines.get(line_index).copied().unwrap_or_default();
    let top = line_index as f32 * laid.line_height;
    let mut left = 0.0_f32;
    let mut width = 0.0_f32;
    let mut length = 0usize;
    let mut cursor = 0.0_f32;
    for cell in line_cells(&advances, line.start, line.end) {
        if cell.0 == text_position || cell.0.saturating_add(cell.1) > text_position {
            left = cursor;
            width = cell.2;
            length = cell.1;
            if trailing_hit {
                left += cell.2;
                width = 0.0;
                length = 0;
            }
            break;
        }
        cursor += cell.2;
        left = cursor;
        width = 0.0;
        length = 0;
    }
    write_bytes(&mut *ctx.engine, point_x_out, &left.to_le_bytes())?;
    write_bytes(&mut *ctx.engine, point_y_out, &top.to_le_bytes())?;
    let metrics = hit_metrics_bytes(
        u32::try_from(text_position).unwrap_or(u32::MAX),
        u32::try_from(length).unwrap_or(u32::MAX),
        left,
        top,
        width,
        laid.line_height,
    );
    write_bytes(&mut *ctx.engine, metrics_out, &metrics)?;
    ctx.finish(S_OK)
}

/// The measured layout plus the string and advances the hit tests need.
fn layout_snapshot(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Option<(LaidOut, Vec<u16>, Vec<(usize, usize, f32)>)> {
    let laid = laid_out(ctx, this)?;
    let state = ctx.state.dwrite();
    let layout = state.layout(this)?;
    Some((laid, layout.units.clone(), char_advances(layout)))
}

// ── IDWriteTypography (6 slots) ────────────────────────────────────────────

/// `IDWriteTypography`.
fn dispatch_typography(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    match slot {
        // 3: AddFontFeature(fontFeature, textRange)
        3 => {
            let added = {
                let state = ctx.state.dwrite();
                match state.typography_mut(this) {
                    Some(record) => {
                        record.feature_count = record.feature_count.saturating_add(1);
                        true
                    }
                    None => false,
                }
            };
            if added {
                ctx.finish(S_OK)
            } else {
                ctx.finish(E_INVALIDARG)
            }
        }
        // 4: GetFontFeatureCount()
        4 => {
            let count = ctx
                .state
                .dwrite()
                .typography(this)
                .map_or(0, |record| u64::from(record.feature_count));
            ctx.finish(count)
        }
        // 5: GetFontFeature(fontFeatureIndex, fontFeature) — the features WIE
        // counted carry no tag of their own, so every slot reports the empty
        // feature `{ tag: 0, parameter: 0 }`.
        5 => {
            let index = read_u32_arg(ctx, 1)?;
            let count = ctx
                .state
                .dwrite()
                .typography(this)
                .map_or(0, |record| record.feature_count);
            if index >= count {
                return ctx.finish(E_INVALIDARG);
            }
            finish_struct(ctx, 2, &FieldBytes::default().u32(0).u32(0).take())
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── IDWriteRenderingParams (11 slots) ───────────────────────────────────────

/// `IDWriteRenderingParams`.
fn dispatch_rendering_params(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    let Some(params) = ctx.state.dwrite().rendering_params(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    match slot {
        // 3: GetGamma()
        3 => finish_f32(ctx, params.gamma),
        // 4: GetEnhancedContrast()
        4 => finish_f32(ctx, params.enhanced_contrast),
        // 5: GetClearTypeLevel()
        5 => finish_f32(ctx, params.clear_type_level),
        // 6: GetPixelGeometry()
        6 => ctx.finish(u64::from(params.pixel_geometry)),
        // 7: GetRenderingMode(); 10: GetRenderingMode1()
        7 | 10 => ctx.finish(u64::from(params.rendering_mode)),
        // 8: GetGrayscaleEnhancedContrast()
        8 => finish_f32(ctx, params.grayscale_enhanced_contrast),
        // 9: GetGridFitMode() — `DWRITE_GRID_FIT_MODE_DEFAULT`; the mode a guest
        // creates its parameters with is not kept, nothing here hints.
        9 => ctx.finish(0),
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── IDWriteGlyphRunAnalysis (5 slots) ──────────────────────────────────────

/// `IDWriteGlyphRunAnalysis`.
///
/// The analysis holds the rasterized coverage `CreateGlyphRunAnalysis`
/// composited (see [`analyze_glyph_run`]): `GetAlphaTextureBounds` reports the
/// texture's own integer rect and `CreateAlphaTexture` copies the requested
/// sub-rect of it into the guest buffer. Only the texture type the analysis's
/// rendering mode produces is answered — the mismatched type sees the empty
/// rect / `E_INVALIDARG` real DirectWrite reports, and Qt (which always asks
/// for its own render mode's type) never takes that branch.
fn dispatch_glyph_run_analysis(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    let Some(analysis) = ctx.state.dwrite().glyph_run_analysis(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    match slot {
        // 3: GetAlphaTextureBounds(textureType, textureBounds)
        3 => {
            let texture_type = read_u32_arg(ctx, 1)?;
            let (left, top, right, bottom) = if texture_type == analysis.texture_type {
                (analysis.left, analysis.top, analysis.right, analysis.bottom)
            } else {
                (0, 0, 0, 0)
            };
            let bounds = FieldBytes::default()
                .i32(left)
                .i32(top)
                .i32(right)
                .i32(bottom)
                .take();
            finish_struct(ctx, 2, &bounds)
        }
        // 4: CreateAlphaTexture(textureType, textureBounds, alphaValues, bufferSize)
        4 => {
            let texture_type = read_u32_arg(ctx, 1)?;
            if texture_type != analysis.texture_type {
                return ctx.finish(E_INVALIDARG);
            }
            create_alpha_texture(ctx, &analysis, 2, 3, 4)
        }
        // 5: GetAlphaBlendParams(renderingParams, gamma, enhancedContrast,
        //     clearTypeLevel)
        5 => {
            let params = arg(&mut *ctx.engine, 1)?;
            let Some(ObjectRecord::RenderingParams(params)) = ctx.state.dwrite().record(params)
            else {
                return ctx.finish(E_INVALIDARG);
            };
            let values = [
                params.gamma,
                params.enhanced_contrast,
                params.clear_type_level,
            ];
            for (index, value) in (2..).zip(values) {
                let out = arg(&mut *ctx.engine, index)?;
                if out == 0 {
                    return ctx.finish(E_POINTER);
                }
                write_u32(&mut *ctx.engine, out, value.to_bits())?;
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── IDWriteLocalizedStrings (9 slots) ──────────────────────────────────────

/// `IDWriteLocalizedStrings`.
fn dispatch_localized_strings(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    match slot {
        // 3: GetCount()
        3 => {
            let count = ctx
                .state
                .dwrite()
                .strings(this)
                .map_or(0, |record| u64::from(record.count()));
            ctx.finish(count)
        }
        // 4: FindLocaleName(localeName, index, exists)
        4 => {
            let locale_ptr = arg(&mut *ctx.engine, 1)?;
            let locale = read_utf16_arg(ctx, locale_ptr, u32::MAX)?;
            let index_out = arg(&mut *ctx.engine, 2)?;
            let exists_out = arg(&mut *ctx.engine, 3)?;
            if index_out == 0 || exists_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let matched = ctx
                .state
                .dwrite()
                .strings(this)
                .is_some_and(|record| record.locale.eq_ignore_ascii_case(&locale));
            write_u32(&mut *ctx.engine, index_out, 0)?;
            write_u32(&mut *ctx.engine, exists_out, u32::from(matched))?;
            ctx.finish(S_OK)
        }
        // 5: GetLocaleNameLength(index, length)
        5 => {
            let index = read_u32_arg(ctx, 1)?;
            let Some(length) = strings_locale_length(ctx, this, index) else {
                return ctx.finish(E_INVALIDARG);
            };
            finish_u32(ctx, 2, length)
        }
        // 6: GetLocaleName(index, localeName, size)
        6 => {
            let index = read_u32_arg(ctx, 1)?;
            let Some(locale) = strings_locale(ctx, this, index) else {
                return ctx.finish(E_INVALIDARG);
            };
            write_wide_out(ctx, 2, 3, &locale)
        }
        // 7: GetStringLength(index, length)
        7 => {
            let index = read_u32_arg(ctx, 1)?;
            let Some(length) = strings_length(ctx, this, index) else {
                return ctx.finish(E_INVALIDARG);
            };
            finish_u32(ctx, 2, length)
        }
        // 8: GetString(index, stringBuffer, size)
        8 => {
            let index = read_u32_arg(ctx, 1)?;
            let Some(text) = strings_text(ctx, this, index) else {
                return ctx.finish(E_INVALIDARG);
            };
            write_wide_out(ctx, 2, 3, &text)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The locale's UTF-16 length at `index`, or `None` when `index` is out of range.
fn strings_locale_length(ctx: &mut HandlerContext<'_>, this: u64, index: u32) -> Option<u32> {
    let record = ctx.state.dwrite().strings(this)?;
    if usize::try_from(index).unwrap_or(usize::MAX) >= record.strings.len() {
        return None;
    }
    Some(u32::try_from(wide_length(&record.locale)).unwrap_or(u32::MAX))
}

/// The locale at `index`, or `None` when `index` is out of range.
fn strings_locale(ctx: &mut HandlerContext<'_>, this: u64, index: u32) -> Option<String> {
    let record = ctx.state.dwrite().strings(this)?;
    if usize::try_from(index).unwrap_or(usize::MAX) >= record.strings.len() {
        return None;
    }
    Some(record.locale.clone())
}

/// The string's UTF-16 length at `index`.
fn strings_length(ctx: &mut HandlerContext<'_>, this: u64, index: u32) -> Option<u32> {
    let record = ctx.state.dwrite().strings(this)?;
    let text = record.get(index)?;
    Some(u32::try_from(wide_length(text)).unwrap_or(u32::MAX))
}

/// The string at `index`.
fn strings_text(ctx: &mut HandlerContext<'_>, this: u64, index: u32) -> Option<String> {
    let record = ctx.state.dwrite().strings(this)?;
    record.get(index).map(str::to_owned)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::{
        CollectionRecord, FieldBytes, LaidLine, LaidOut, TextFormatRecord, find_family, lay_out,
        measure, text_metrics_bytes,
    };
    use crate::HandlerContext;
    use crate::WinApiState;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};

    /// GDI-compatible advances land on whole pixels at the requested ppem
    /// (1000 upem, 12 ppem: 556 units = 6.672 px → 7 px → 583 units), and only
    /// the GDI and ALIASED modes snap pen positions on both axes.
    #[test]
    fn gdi_compatible_advances_round_to_whole_pixels() {
        let mut row = vec![0_u8; 28];
        row[4..8].copy_from_slice(&556_u32.to_le_bytes());
        super::round_advances_to_pixels(&mut row, 1000.0, 12.0);
        let advance = u32::from_le_bytes(row[4..8].try_into().unwrap());
        assert_eq!(advance, 583);
        assert_eq!((advance as f32 * 12.0 / 1000.0).round(), 7.0);
        assert_eq!(super::pixel_snapping(2), (true, true), "GDI_CLASSIC");
        assert_eq!(super::pixel_snapping(4), (false, true), "NATURAL");
        assert_eq!(
            super::pixel_snapping(5),
            (false, false),
            "NATURAL_SYMMETRIC"
        );
    }
    use wie_cpu::{CpuEngine, IcedCpu};

    /// Guest scratch page for names, out-pointers and buffers.
    const BUF: u64 = 0x20_000;
    /// Guest heap region the `test_state_with_bump_heap` fixture models, and
    /// the control block whose first qword is its bump cursor.
    const HEAP_BASE: u64 = 0x2000;
    /// The stack top `test_engine` seeds, and the base of the shadow space.
    const STACK_TOP: u64 = 0x100_FF00;
    const SHADOW: u64 = 0x28;

    /// Test engine and state with the guest heap's bump cursor seeded.
    ///
    /// The cursor lives in the guest control block, which a fresh fixture
    /// leaves zeroed — and a zero cursor is an exhausted heap, so every COM
    /// allocation would answer `E_OUTOFMEMORY` before reaching any handler.
    fn setup() -> (IcedCpu, WinApiState) {
        let mut engine = test_engine();
        engine
            .mem_write(HEAP_BASE, &HEAP_BASE.to_le_bytes())
            .expect("seed bump cursor");
        (engine, test_state_with_bump_heap())
    }

    fn read_u64(engine: &mut IcedCpu, address: u64) -> u64 {
        let mut bytes = [0_u8; 8];
        engine.mem_read(address, &mut bytes).expect("read u64");
        u64::from_le_bytes(bytes)
    }

    fn read_u32(engine: &mut IcedCpu, address: u64) -> u32 {
        let mut bytes = [0_u8; 4];
        engine.mem_read(address, &mut bytes).expect("read u32");
        u32::from_le_bytes(bytes)
    }

    fn write_units(engine: &mut IcedCpu, address: u64, text: &str) {
        let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let mut bytes = Vec::with_capacity(units.len() * 2);
        for unit in units {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        engine.mem_write(address, &bytes).expect("write utf-16");
    }

    /// Dispatch one `dwrite` name with `args` in Win64 positional order.
    fn call(engine: &mut IcedCpu, state: &mut WinApiState, name: &str, args: &[u64]) -> u64 {
        engine.write_rsp(STACK_TOP).expect("reset stack");
        engine
            .mem_write(STACK_TOP, &0_u64.to_le_bytes())
            .expect("return address");
        for (index, value) in args.iter().enumerate() {
            match index {
                0 => engine.write_rcx(*value).expect("rcx"),
                1 => engine.write_rdx(*value).expect("rdx"),
                2 => engine.write_r8(*value).expect("r8"),
                3 => engine.write_r9(*value).expect("r9"),
                other => {
                    let offset = u64::try_from(other - 4).expect("stack index") * 8;
                    engine
                        .mem_write(STACK_TOP + SHADOW + offset, &value.to_le_bytes())
                        .expect("stack argument");
                }
            }
        }
        let mut ctx = HandlerContext::new(engine, test_environment(), state);
        super::dispatch_dwrite(&mut ctx, name)
            .expect("dispatch error")
            .expect("handler missing")
            .return_value
    }

    /// A factory object, via the real export.
    fn factory(engine: &mut IcedCpu, state: &mut WinApiState) -> u64 {
        engine
            .mem_write(BUF, &super::IID_IDWRITE_FACTORY)
            .expect("iid");
        assert_eq!(
            call(engine, state, "dwritecreatefactory", &[0, BUF, BUF + 0x10]),
            0
        );
        let factory = read_u64(engine, BUF + 0x10);
        assert_ne!(factory, 0, "DWriteCreateFactory must return a factory");
        factory
    }

    #[test]
    fn create_factory_builds_a_shared_factory_and_a_font_collection() {
        let (mut engine, mut state) = setup();
        let factory = factory(&mut engine, &mut state);

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFactory::Slot3",
                &[factory, BUF + 0x20]
            ),
            0
        );
        let collection = read_u64(&mut engine, BUF + 0x20);
        assert_ne!(
            collection, 0,
            "GetSystemFontCollection must return a collection"
        );

        // The collection always answers at least one family: the host's own
        // list, or the synthetic "Segoe UI" entry on a fontless host.
        let count = call(
            &mut engine,
            &mut state,
            "IDWriteFontCollection::Slot3",
            &[collection],
        );
        assert!(count >= 1, "a collection needs at least one family");
    }

    #[test]
    fn create_factory_rejects_an_unknown_iid_and_an_unknown_type() {
        let (mut engine, mut state) = setup();
        engine.mem_write(BUF, &[0xFF_u8; 16]).expect("iid");
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "dwritecreatefactory",
                &[0, BUF, BUF + 0x10]
            ),
            super::E_NOINTERFACE
        );
        assert_eq!(read_u64(&mut engine, BUF + 0x10), 0);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "dwritecreatefactory",
                &[7, 0, BUF + 0x10]
            ),
            super::E_INVALIDARG
        );
    }

    #[test]
    fn text_format_round_trips_its_creation_parameters_and_returns_floats_in_xmm0() {
        let (mut engine, mut state) = setup();
        let factory = factory(&mut engine, &mut state);
        write_units(&mut engine, BUF, "Helvetica");
        write_units(&mut engine, BUF + 0x40, "en-us");

        let font_size = 18.5_f32;
        let size_bits = u64::from(font_size.to_bits());
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFactory::Slot15",
                &[
                    factory,
                    BUF,
                    0,
                    600,
                    1,
                    5,
                    size_bits,
                    BUF + 0x40,
                    BUF + 0x20
                ],
            ),
            0
        );
        let format = read_u64(&mut engine, BUF + 0x20);
        assert_ne!(format, 0, "CreateTextFormat must return a format");

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteTextFormat::Slot22",
                &[format]
            ),
            600,
            "GetFontWeight must report the created weight"
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteTextFormat::Slot23",
                &[format]
            ),
            1
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteTextFormat::Slot24",
                &[format]
            ),
            5
        );

        let returned = call(
            &mut engine,
            &mut state,
            "IDWriteTextFormat::Slot25",
            &[format],
        );
        let bits = u32::try_from(returned & 0xFFFF_FFFF).expect("low dword");
        assert_eq!(f32::from_bits(bits), font_size);
        let xmm0 = engine
            .snapshot_thread_context()
            .xmm
            .first()
            .copied()
            .unwrap_or(0);
        assert_eq!(
            u32::try_from(xmm0 & 0xFFFF_FFFF).expect("xmm0 low dword"),
            font_size.to_bits(),
            "a float return rides XMM0"
        );

        // A layout inherits the 28 format slots, and its own setters start
        // after them: SetFontSize(size in XMM1, { start, length }) is 35.
        write_units(&mut engine, BUF + 0x80, "abcd");
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFactory::Slot18",
                &[factory, BUF + 0x80, 4, format, 0, 0, BUF + 0x20],
            ),
            0
        );
        let layout = read_u64(&mut engine, BUF + 0x20);
        let mut snapshot = engine.snapshot_thread_context();
        if let Some(slot) = snapshot.xmm.get_mut(1) {
            *slot = u128::from(24.0_f32.to_bits());
        }
        engine.restore_thread_context(&snapshot);
        let middle = 1 | (2 << 32);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteTextLayout::Slot35",
                &[layout, 0, middle],
            ),
            0
        );
        // GetFontSize(position, size, range) is 50.
        for (position, size, range) in [
            (0, font_size, 1_u64 << 32),
            (2, 24.0, middle),
            (3, font_size, 3 | (1 << 32)),
        ] {
            assert_eq!(
                call(
                    &mut engine,
                    &mut state,
                    "IDWriteTextLayout::Slot50",
                    &[layout, position, BUF + 0x20, BUF + 0x28],
                ),
                0
            );
            assert_eq!(f32::from_bits(read_u32(&mut engine, BUF + 0x20)), size);
            assert_eq!(read_u64(&mut engine, BUF + 0x28), range);
        }
        // GetLineMetrics(metrics, count, actual) is 59 and writes 24 bytes.
        engine
            .mem_write(BUF + 0x100, &[0xAA; 32])
            .expect("fill the buffer");
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteTextLayout::Slot59",
                &[layout, BUF + 0x100, 1, BUF + 0x20],
            ),
            0
        );
        assert_eq!(read_u32(&mut engine, BUF + 0x100), 4);
        assert_eq!(read_u64(&mut engine, BUF + 0x118), 0xAAAA_AAAA_AAAA_AAAA);
    }

    /// The way gpui picks a font: the collection's set, its matches, the first
    /// one's face, which is one object however often it is asked for.
    #[test]
    fn a_font_set_finds_the_closest_face() {
        let (mut engine, mut state) = setup();
        let factory = factory(&mut engine, &mut state);
        if super::canonical_family(super::font_db(), "Menlo").is_none() {
            return; // No such font on this host.
        }
        write_units(&mut engine, BUF, "Menlo");
        let out = BUF + 0x20;
        let mut make = |name: &str, args: &[u64]| {
            assert_eq!(call(&mut engine, &mut state, name, args), 0, "{name}");
            read_u64(&mut engine, out)
        };
        let system = make("IDWriteFactory::Slot38", &[factory, 0, out, 0]);
        let set = make("IDWriteFontCollection::Slot7", &[system, out]);
        let found = make("IDWriteFontSet::Slot11", &[set, BUF, 700, 5, 0, out]);
        let reference = make("IDWriteFontSet::Slot4", &[found, 0, out]);
        let face = make("IDWriteFontFaceReference::Slot3", &[reference, out]);
        assert_eq!(
            make("IDWriteFontFaceReference::Slot3", &[reference, out]),
            face
        );
        let builder = make("IDWriteFactory::Slot43", &[factory, out]);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFontSetBuilder::Slot5",
                &[builder, found]
            ),
            0
        );
        write_units(&mut engine, BUF, "No Such Font");
        let mut make = |name: &str, args: &[u64]| {
            assert_eq!(call(&mut engine, &mut state, name, args), 0, "{name}");
            read_u64(&mut engine, out)
        };
        let own = make("IDWriteFontSetBuilder::Slot6", &[builder, out]);
        let none = make("IDWriteFontSet::Slot11", &[own, BUF, 400, 5, 0, out]);
        let weight = call(&mut engine, &mut state, "IDWriteFontFace::Slot37", &[face]);
        assert_eq!(weight, 700);
        assert_eq!(
            call(&mut engine, &mut state, "IDWriteFontSet::Slot3", &[none]),
            0
        );
        assert_ne!(
            call(&mut engine, &mut state, "IDWriteFontSet::Slot3", &[own]),
            0
        );
    }

    #[test]
    fn family_names_come_back_through_localized_strings() {
        let (mut engine, mut state) = setup();
        let factory = factory(&mut engine, &mut state);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFactory::Slot3",
                &[factory, BUF + 0x20]
            ),
            0
        );
        let collection = read_u64(&mut engine, BUF + 0x20);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFontCollection::Slot4",
                &[collection, 0, BUF + 0x30],
            ),
            0
        );
        let family = read_u64(&mut engine, BUF + 0x30);
        assert_ne!(family, 0, "GetFontFamily(0) must return a family");

        assert!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFontFamily::Slot4",
                &[family]
            ) >= 1,
            "a family enumerates at least one font"
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFontFamily::Slot6",
                &[family, BUF + 0x40]
            ),
            0
        );
        let names = read_u64(&mut engine, BUF + 0x40);
        assert_ne!(names, 0, "GetFamilyNames must return a string set");
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteLocalizedStrings::Slot3",
                &[names]
            ),
            1
        );
        let length = call(
            &mut engine,
            &mut state,
            "IDWriteLocalizedStrings::Slot7",
            &[names, 0, BUF + 0x60],
        );
        assert_eq!(length, 0);
        let units = read_u32(&mut engine, BUF + 0x60);
        assert!(units >= 1, "a family name is at least one UTF-16 unit");

        // The reported length round-trips through GetString.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteLocalizedStrings::Slot8",
                &[names, 0, BUF + 0x80, u64::from(units) + 1],
            ),
            0
        );
        let mut written = vec![0_u8; usize::try_from(units).expect("units") * 2];
        engine
            .mem_read(BUF + 0x80, &mut written)
            .expect("read name");
        assert!(
            written.iter().any(|byte| *byte != 0),
            "GetString must copy the name into the buffer"
        );
    }

    #[test]
    fn typography_counts_the_features_it_was_given() {
        let (mut engine, mut state) = setup();
        let factory = factory(&mut engine, &mut state);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFactory::Slot16",
                &[factory, BUF + 0x20]
            ),
            0
        );
        let typography = read_u64(&mut engine, BUF + 0x20);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteTypography::Slot4",
                &[typography]
            ),
            0
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteTypography::Slot3",
                &[typography, BUF + 0x30, 0, 4]
            ),
            0
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteTypography::Slot4",
                &[typography]
            ),
            1
        );
        // An index past the count is rejected rather than answered.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteTypography::Slot5",
                &[typography, 1, BUF + 0x40]
            ),
            super::E_INVALIDARG
        );
    }

    #[test]
    fn release_of_the_last_reference_drops_the_object() {
        let (mut engine, mut state) = setup();
        let factory = factory(&mut engine, &mut state);
        assert_eq!(
            call(&mut engine, &mut state, "IDWriteFactory::Slot1", &[factory]),
            2,
            "AddRef reports the new count"
        );
        assert_eq!(
            call(&mut engine, &mut state, "IDWriteFactory::Slot2", &[factory]),
            1
        );
        assert_eq!(
            call(&mut engine, &mut state, "IDWriteFactory::Slot2", &[factory]),
            0
        );
        assert!(state.dwrite().record(factory).is_none());
    }

    #[test]
    fn query_interface_answers_iunknown_and_the_objects_own_iid() {
        let (mut engine, mut state) = setup();
        let factory = factory(&mut engine, &mut state);
        engine.mem_write(BUF + 0x100, &[0_u8; 16]).expect("iid");
        let mut iunknown = [0_u8; 16];
        iunknown[8..].copy_from_slice(&[0xC0, 0, 0, 0, 0, 0, 0, 0x46]);
        engine.mem_write(BUF + 0x100, &iunknown).expect("iid");
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFactory::Slot0",
                &[factory, BUF + 0x100, BUF + 0x120]
            ),
            0
        );
        assert_eq!(read_u64(&mut engine, BUF + 0x120), factory);

        engine.mem_write(BUF + 0x100, &[0x11_u8; 16]).expect("iid");
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFactory::Slot0",
                &[factory, BUF + 0x100, BUF + 0x120]
            ),
            super::E_NOINTERFACE
        );
        assert_eq!(read_u64(&mut engine, BUF + 0x120), 0);
    }

    #[test]
    fn factory_answers_query_interface_for_every_version_up_to_factory6() {
        let (mut engine, mut state) = setup();
        // DWriteCreateFactory itself accepts the versioned IIDs.
        engine
            .mem_write(BUF, &super::IID_IDWRITE_FACTORY6)
            .expect("iid");
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "dwritecreatefactory",
                &[0, BUF, BUF + 0x10]
            ),
            0
        );
        let factory = read_u64(&mut engine, BUF + 0x10);
        assert_ne!(factory, 0);

        // And the returned object answers QueryInterface for each of them.
        for iid in [
            super::IID_IDWRITE_FACTORY,
            super::IID_IDWRITE_FACTORY1,
            super::IID_IDWRITE_FACTORY2,
            super::IID_IDWRITE_FACTORY3,
            super::IID_IDWRITE_FACTORY4,
            super::IID_IDWRITE_FACTORY5,
            super::IID_IDWRITE_FACTORY6,
        ] {
            engine.mem_write(BUF + 0x100, &iid).expect("iid");
            assert_eq!(
                call(
                    &mut engine,
                    &mut state,
                    "IDWriteFactory::Slot0",
                    &[factory, BUF + 0x100, BUF + 0x120]
                ),
                0,
                "QueryInterface for a versioned factory IID must succeed"
            );
            assert_eq!(read_u64(&mut engine, BUF + 0x120), factory);
        }
    }

    #[test]
    fn factory6_get_system_font_collection_enumerates_families() {
        let (mut engine, mut state) = setup();
        let factory = factory(&mut engine, &mut state);

        // Factory6::GetSystemFontCollection(includeDownloadable=false,
        // familyModel=typographic, ppCollection).
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFactory::Slot51",
                &[
                    factory,
                    0,
                    super::FONT_FAMILY_MODEL_TYPOGRAPHIC.into(),
                    BUF + 0x20
                ],
            ),
            0
        );
        let collection = read_u64(&mut engine, BUF + 0x20);
        assert_ne!(collection, 0, "Factory6 must return a collection");

        let count = call(
            &mut engine,
            &mut state,
            "IDWriteFontCollection::Slot3",
            &[collection],
        );
        assert!(count >= 1, "the collection has at least one family");

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFontCollection::Slot4",
                &[collection, 0, BUF + 0x30],
            ),
            0
        );
        let family = read_u64(&mut engine, BUF + 0x30);
        assert_ne!(family, 0, "GetFontFamily(0) must return a family");

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFontFamily::Slot6",
                &[family, BUF + 0x40]
            ),
            0
        );
        let names = read_u64(&mut engine, BUF + 0x40);
        assert_ne!(names, 0, "GetFamilyNames must return a string set");
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteLocalizedStrings::Slot3",
                &[names]
            ),
            1
        );
        call(
            &mut engine,
            &mut state,
            "IDWriteLocalizedStrings::Slot7",
            &[names, 0, BUF + 0x60],
        );
        let units = read_u32(&mut engine, BUF + 0x60);
        assert!(units >= 1, "a family name is at least one UTF-16 unit");

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteLocalizedStrings::Slot8",
                &[names, 0, BUF + 0x80, u64::from(units) + 1],
            ),
            0
        );
        let mut written = vec![0_u8; usize::try_from(units).expect("units") * 2];
        engine
            .mem_read(BUF + 0x80, &mut written)
            .expect("read name");
        assert!(
            written.iter().any(|byte| *byte != 0),
            "the family name is non-empty"
        );
    }

    #[test]
    fn gdi_interop_converts_a_font_face_to_logfont() {
        let (mut engine, mut state) = setup();
        let factory = factory(&mut engine, &mut state);

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFactory::Slot17",
                &[factory, BUF + 0x20]
            ),
            0
        );
        let interop = read_u64(&mut engine, BUF + 0x20);
        assert_ne!(interop, 0, "GetGdiInterop must return an object");

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFactory::Slot3",
                &[factory, BUF + 0x30]
            ),
            0
        );
        let collection = read_u64(&mut engine, BUF + 0x30);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFontCollection::Slot4",
                &[collection, 0, BUF + 0x40],
            ),
            0
        );
        let family = read_u64(&mut engine, BUF + 0x40);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFontFamily::Slot5",
                &[family, 0, BUF + 0x50],
            ),
            0
        );
        let font = read_u64(&mut engine, BUF + 0x50);
        assert_ne!(font, 0);
        let weight = call(&mut engine, &mut state, "IDWriteFont::Slot4", &[font]);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFont::Slot13",
                &[font, BUF + 0x60]
            ),
            0
        );
        let face = read_u64(&mut engine, BUF + 0x60);
        assert_ne!(face, 0, "CreateFontFace must return a face");

        // IDWriteGdiInterop::ConvertFontFaceToLOGFONT(face, logfont).
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteGdiInterop::Slot5",
                &[interop, face, BUF + 0x70],
            ),
            0
        );
        let charset = read_u32(&mut engine, BUF + 0x70 + super::LOGFONTW_CHARSET as u64) & 0xFF;
        assert_eq!(charset, u32::from(super::DEFAULT_CHARSET));
        let weight_raw = read_u32(&mut engine, BUF + 0x70 + super::LOGFONTW_WEIGHT as u64);
        assert_eq!(
            u64::from(weight_raw),
            weight,
            "lfWeight must match the font's weight"
        );
        let mut name = vec![0_u8; 2 * super::LF_FACESIZE];
        engine
            .mem_read(BUF + 0x70 + super::LOGFONTW_FACENAME as u64, &mut name)
            .expect("read face name");
        assert!(
            name.iter().any(|byte| *byte != 0),
            "lfFaceName must carry the face name"
        );
    }

    #[test]
    fn a_long_line_wraps_at_its_last_space() {
        let units: Vec<u16> = "aaa bbb".encode_utf16().collect();
        // Every character advances 10 DIPs, so "aaa bbb" is 70 wide and
        // "aaa " 40: a 45-wide box holds one word per line.
        let lines = lay_out(&units, 45.0, true, |_| 10.0);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].width, 30.0);
        assert_eq!(lines[0].width_including_trailing, 40.0);
        assert_eq!(lines[0].trailing_whitespace, 1);
        assert_eq!(lines[0].end, 4);
        assert_eq!(lines[1].width, 30.0);
        assert_eq!(lines[1].newline, 0);
    }

    #[test]
    fn hard_breaks_end_lines_and_an_unbounded_box_never_wraps() {
        let units: Vec<u16> = "one\ntwo".encode_utf16().collect();
        let lines = lay_out(&units, 1.0, false, |_| 10.0);
        assert_eq!(lines.len(), 2, "no wrapping with `wrap == false`");
        assert_eq!(lines[0].newline, 1);
        assert_eq!(lines[0].end, 4, "the newline belongs to the first line");
        assert_eq!(lines[1].width, 30.0);

        let crlf: Vec<u16> = "a\r\nb".encode_utf16().collect();
        let lines = lay_out(&crlf, f32::INFINITY, true, |_| 10.0);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].newline, 2, "\\r\\n is one two-unit newline");
        assert_eq!(lines[0].end, 3);

        // A trailing newline leaves DirectWrite's empty final line.
        let trailing: Vec<u16> = "a\n".encode_utf16().collect();
        assert_eq!(lay_out(&trailing, 0.0, true, |_| 10.0).len(), 2);
    }

    #[test]
    fn measure_reports_one_empty_line_for_empty_text() {
        let format = TextFormatRecord {
            family: "WIE No Such Family".to_owned(),
            font_size: 12.0,
            ..TextFormatRecord::default()
        };
        let laid = measure(&[], &format, &[], f32::INFINITY);
        assert_eq!(laid.lines.len(), 1);
        assert_eq!(laid.width, 0.0);
        assert!(laid.line_height >= 0.0);
        assert_eq!(laid.height(), laid.line_height);
    }

    #[test]
    fn text_metrics_encode_36_bytes_with_the_line_count_in_the_tail() {
        let laid = LaidOut {
            lines: vec![LaidLine::default(), LaidLine::default()],
            width: 12.5,
            width_including_trailing: 15.0,
            line_height: 10.0,
            ascent: 8.0,
        };
        let bytes = text_metrics_bytes(&laid, 40.0, 20.0);
        assert_eq!(bytes.len(), 36);
        let width = f32::from_le_bytes(bytes.get(8..12).expect("width").try_into().expect("4"));
        assert_eq!(width, 12.5);
        let height = f32::from_le_bytes(bytes.get(16..20).expect("height").try_into().expect("4"));
        assert_eq!(height, 20.0);
        let line_count =
            u32::from_le_bytes(bytes.get(32..36).expect("lineCount").try_into().expect("4"));
        assert_eq!(line_count, 2);
    }

    #[test]
    fn find_family_name_is_case_insensitive_and_reports_a_miss() {
        let record = CollectionRecord {
            families: Some(vec!["Helvetica".to_owned(), "Zapfino".to_owned()]),
            custom: std::sync::Arc::default(),
        };
        assert_eq!(find_family(&record, "helvetica"), Some((0, true)));
        assert_eq!(find_family(&record, "ZAPFINO"), Some((1, true)));
        assert_eq!(find_family(&record, "WIE No Such Family"), None);
    }

    #[test]
    fn unknown_family_names_fall_back_to_the_synthetic_entry() {
        let record = CollectionRecord {
            families: Some(vec![super::DEFAULT_FAMILY.to_owned()]),
            custom: std::sync::Arc::default(),
        };
        assert_eq!(find_family(&record, "Segoe UI"), Some((0, true)));
        assert_eq!(find_family(&record, "segoe ui"), Some((0, true)));
    }

    #[test]
    fn field_bytes_write_little_endian_structs_in_order() {
        let bytes = FieldBytes::default().u32(1).f32(2.0).u32(3).take();
        assert_eq!(bytes.len(), 12);
        assert_eq!(bytes.get(0..4), Some(&1_u32.to_le_bytes()[..]));
        assert_eq!(bytes.get(4..8), Some(&2.0_f32.to_le_bytes()[..]));
        assert_eq!(bytes.get(8..12), Some(&3_u32.to_le_bytes()[..]));
    }

    /// A face object for one family whose font file really carries the `tag`
    /// table, plus the factory, the family's index in the collection, its
    /// name, axes and resolved database id.
    fn face_with_table(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        tag: &[u8; 4],
    ) -> (u64, u64, usize, String, super::FaceAxes, fontdb::ID) {
        let factory = factory(engine, state);
        assert_eq!(
            call(
                engine,
                state,
                "IDWriteFactory::Slot3",
                &[factory, BUF + 0x20]
            ),
            0
        );
        let collection = read_u64(engine, BUF + 0x20);
        let count = call(engine, state, "IDWriteFontCollection::Slot3", &[collection]);
        for index in 0..count {
            assert_eq!(
                call(
                    engine,
                    state,
                    "IDWriteFontCollection::Slot4",
                    &[collection, index, BUF + 0x30],
                ),
                0
            );
            let family = read_u64(engine, BUF + 0x30);
            assert_eq!(
                call(
                    engine,
                    state,
                    "IDWriteFontFamily::Slot5",
                    &[family, 0, BUF + 0x50],
                ),
                0
            );
            let font = read_u64(engine, BUF + 0x50);
            assert_eq!(
                call(engine, state, "IDWriteFont::Slot13", &[font, BUF + 0x60]),
                0
            );
            let face = read_u64(engine, BUF + 0x60);
            // Host side: the same family → first face → database id the COM
            // path resolves, checked for the table.
            let families = super::system_family_list();
            let name = families
                .get(usize::try_from(index).expect("index"))
                .expect("family")
                .clone();
            let axes = super::family_faces(&name)[0];
            let id = super::resolve_face(&name, axes).expect("face id");
            let has_table = super::font_db()
                .with_face_data(id, |data, file_index| {
                    super::sfnt_table_bytes(data, file_index, tag).is_some()
                })
                .unwrap_or(false);
            if has_table {
                return (
                    factory,
                    face,
                    usize::try_from(index).expect("index"),
                    name,
                    axes,
                    id,
                );
            }
        }
        panic!("no system face carries the {tag:?} table");
    }

    #[test]
    fn a_collection_counts_table_offsets_from_the_file_start() {
        let mut file = b"ttcf\0\x01\0\0\0\0\0\x01\0\0\0\x10".to_vec();
        // The one face at 16: an sfnt header with one table, at 44.
        file.extend(b"\0\x01\0\0\0\x01\0\0\0\0\0\0");
        file.extend(b"cmap\0\0\0\0\0\0\0\x2c\0\0\0\x04");
        file.extend(b"data");
        let table = super::sfnt_table_bytes(&file, 0, b"cmap");
        assert_eq!(table.as_deref(), Some(b"data".as_slice()));
    }

    #[test]
    fn face_metrics_carry_a_glyph_box_in_left_top_right_bottom_order() {
        let (mut engine, mut state) = setup();
        let (_, face, ..) = face_with_table(&mut engine, &mut state, b"head");
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFontFace::Slot18",
                &[face, BUF + 0x80],
            ),
            0
        );
        let [left, top] = [0x94, 0x96].map(|at| read_u32(&mut engine, BUF + at) as u16 as i16);
        let [right, bottom] = [0x98, 0x9A].map(|at| read_u32(&mut engine, BUF + at) as u16 as i16);
        assert!(
            left < right && bottom < top,
            "{left} {top} {right} {bottom}"
        );
    }

    /// Firefox asks a face for its path and draws with the font at that path.
    #[test]
    fn a_font_file_has_a_path_that_opens_the_same_face() {
        let (mut engine, mut state) = setup();
        let root = std::env::temp_dir().join(format!("wie-font-path-{}", std::process::id()));
        std::fs::create_dir_all(root.join("drive_c")).expect("bottle");
        state.file_io.bottle_root = Some(root.clone());
        state.file_io.volumes.bottle_root = Some(root.clone());
        let (factory, face, ..) = face_with_table(&mut engine, &mut state, b"glyf");
        let mut ok = |engine: &mut IcedCpu, name: &str, args: &[u64]| {
            assert_eq!(call(engine, &mut state, name, args), 0, "{name}");
        };
        engine
            .mem_write(BUF + 0x100, &1_u32.to_le_bytes())
            .expect("count");
        ok(
            &mut engine,
            "IDWriteFontFace::Slot4",
            &[face, BUF + 0x100, BUF + 0x108],
        );
        let file = read_u64(&mut engine, BUF + 0x108);
        ok(
            &mut engine,
            "IDWriteFontFile::Slot3",
            &[file, BUF + 0x110, BUF + 0x118],
        );
        ok(&mut engine, "IDWriteFontFile::Slot4", &[file, BUF + 0x120]);
        let key = read_u64(&mut engine, BUF + 0x110);
        let loader = read_u64(&mut engine, BUF + 0x120);
        ok(
            &mut engine,
            "IDWriteFontFileLoader::Slot5",
            &[loader, key, 4, BUF + 0x200, 260],
        );
        ok(
            &mut engine,
            "IDWriteFactory::Slot7",
            &[factory, BUF + 0x200, 0, BUF + 0x128],
        );
        let index = call(&mut engine, &mut state, "IDWriteFontFace::Slot5", &[face]);
        let args = [factory, 1, 1, BUF + 0x128, index, 0, BUF + 0x130];
        assert_eq!(
            call(&mut engine, &mut state, "IDWriteFactory::Slot9", &args),
            0
        );
        let opened = read_u64(&mut engine, BUF + 0x130);
        let glyphs = [face, opened]
            .map(|face| call(&mut engine, &mut state, "IDWriteFontFace::Slot9", &[face]));
        assert_eq!(glyphs[0], glyphs[1], "the same font");
        engine
            .mem_write(BUF + 0x200, b"C\0:\0\\\0x\0\0\0")
            .expect("path");
        let args = [factory, BUF + 0x200, 0, BUF + 0x128];
        assert_eq!(
            call(&mut engine, &mut state, "IDWriteFactory::Slot7", &args),
            super::font_file::DWRITE_E_FILENOTFOUND
        );
        std::fs::remove_dir_all(root).expect("clean up");
    }

    #[test]
    fn try_get_font_table_returns_the_real_sfnt_table_bytes() {
        let (mut engine, mut state) = setup();
        let (_factory, face, _index, _family, _axes, id) =
            face_with_table(&mut engine, &mut state, b"OS/2");

        // DWRITE_MAKE_OPENTYPE_TAG packs its ASCII bytes little-endian, so
        // 'OS/2' arrives as 0x322F534F.
        let tag = u32::from_le_bytes(*b"OS/2");
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFontFace::Slot12",
                &[
                    face,
                    u64::from(tag),
                    BUF + 0x80,
                    BUF + 0x90,
                    BUF + 0xA0,
                    BUF + 0xB0
                ],
            ),
            0
        );
        assert_eq!(read_u32(&mut engine, BUF + 0xB0), 1, "OS/2 must exist");
        let size = read_u32(&mut engine, BUF + 0x90);
        assert!(size > 0, "the table has bytes");
        let data = read_u64(&mut engine, BUF + 0x80);
        let context = read_u64(&mut engine, BUF + 0xA0);
        assert_ne!(data, 0, "the table data pointer is a guest block");
        assert_eq!(data, context, "the table context is the same block");

        // The bytes must be the file's own table, not a shaped substitute.
        let expected = super::font_db()
            .with_face_data(id, |file, file_index| {
                super::sfnt_table_bytes(file, file_index, b"OS/2")
            })
            .expect("face file")
            .expect("OS/2 table");
        assert_eq!(usize::try_from(size).expect("size"), expected.len());
        let mut bytes = vec![0_u8; expected.len()];
        engine.mem_read(data, &mut bytes).expect("read table");
        assert_eq!(bytes, expected);

        // Releasing the context frees the guest block for the next table.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFontFace::Slot13",
                &[face, context]
            ),
            0
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFontFace::Slot12",
                &[
                    face,
                    u64::from(u32::from_le_bytes(*b"zzzz")),
                    BUF + 0x80,
                    BUF + 0x90,
                    BUF + 0xA0,
                    BUF + 0xB0
                ],
            ),
            0
        );
        assert_eq!(read_u32(&mut engine, BUF + 0xB0), 0, "no such table");
        assert_eq!(read_u64(&mut engine, BUF + 0x80), 0);
    }

    #[test]
    fn glyph_outline_commands_shape_h_into_closed_finite_figures() {
        let font =
            super::font_for(super::DEFAULT_FAMILY, super::FaceAxes::default()).expect("font");
        let upem = ab_glyph::Font::units_per_em(&font)
            .filter(|upem| *upem > 0.0)
            .unwrap_or(1000.0);
        let em_size = 64.0_f32;
        let scale = em_size / upem;
        let glyph = ab_glyph::Font::glyph_id(&font, 'H');
        let baseline = 120.0_f32;
        let cmds = super::glyph_outline_cmds(&font, glyph.0, scale, [0.0, baseline]);

        let begins = cmds
            .iter()
            .filter(|cmd| matches!(cmd, super::OutlineCmd::Begin(_)))
            .count();
        let ends = cmds
            .iter()
            .filter(|cmd| matches!(cmd, super::OutlineCmd::End))
            .count();
        assert!(begins >= 1, "the H traces at least one figure");
        assert_eq!(begins, ends, "every BeginFigure has its EndFigure");

        // Runs are never empty, and every point is finite.
        let mut min = [f32::MAX; 2];
        let mut max = [f32::MIN; 2];
        let mut finite = true;
        let mut nonempty = true;
        let mut extend = |point: &[f32; 2]| {
            finite &= point[0].is_finite() && point[1].is_finite();
            min[0] = min[0].min(point[0]);
            min[1] = min[1].min(point[1]);
            max[0] = max[0].max(point[0]);
            max[1] = max[1].max(point[1]);
        };
        for cmd in &cmds {
            match cmd {
                super::OutlineCmd::Begin(point) => extend(point),
                super::OutlineCmd::Lines(points) => {
                    nonempty &= !points.is_empty();
                    for point in points {
                        extend(point);
                    }
                }
                super::OutlineCmd::Beziers(segments) => {
                    nonempty &= !segments.is_empty();
                    for segment in segments {
                        for point in segment {
                            extend(point);
                        }
                    }
                }
                super::OutlineCmd::End => {}
            }
        }
        assert!(finite, "every point is finite");
        assert!(nonempty, "every run carries at least one element");

        // The traced bounds are the glyph's scaled outline bounds, flipped
        // y-down and set on the pen's baseline.
        let bounds = ab_glyph::Font::outline(&font, glyph)
            .expect("outline")
            .bounds;
        // ab_glyph's `Rect` names its corners, not its numeric extremes: in
        // the y-up outline space `min.y` is the glyph's top and `max.y` its
        // bottom, which the flip exchanges.
        let expected = [
            (min[0], bounds.min.x * scale),
            (max[0], bounds.max.x * scale),
            (min[1], baseline - bounds.min.y * scale),
            (max[1], baseline - bounds.max.y * scale),
        ];
        for (got, want) in expected {
            assert!(
                (got - want).abs() < 1.0,
                "traced bound {got} should sit near {want}"
            );
        }
    }

    #[test]
    fn factory2_glyph_run_analysis_rasterizes_the_ink_of_h() {
        let (mut engine, mut state) = setup();
        let (factory, face, _index, family, axes, _id) =
            face_with_table(&mut engine, &mut state, b"OS/2");
        let glyph = ab_glyph::Font::glyph_id(&super::font_for(&family, axes).expect("font"), 'H').0;

        // DWRITE_GLYPH_RUN { fontFace, fontEmSize = 32, glyphCount = 1,
        // glyphIndices, glyphAdvances, glyphOffsets, isSideways, bidiLevel }.
        let run = BUF + 0x100;
        let write_u64_at = |engine: &mut IcedCpu, address: u64, value: u64| {
            engine
                .mem_write(address, &value.to_le_bytes())
                .expect("write u64");
        };
        let write_u32_at = |engine: &mut IcedCpu, address: u64, value: u32| {
            engine
                .mem_write(address, &value.to_le_bytes())
                .expect("write u32");
        };
        write_u64_at(&mut engine, run, face);
        write_u32_at(&mut engine, run + 8, 32.0_f32.to_bits());
        write_u32_at(&mut engine, run + 12, 1);
        write_u64_at(&mut engine, run + 16, BUF + 0x140);
        write_u64_at(&mut engine, run + 24, BUF + 0x148);
        write_u64_at(&mut engine, run + 32, BUF + 0x150);
        write_u32_at(&mut engine, run + 40, 0);
        write_u32_at(&mut engine, run + 44, 0);
        engine
            .mem_write(BUF + 0x140, &glyph.to_le_bytes())
            .expect("glyph index");
        engine
            .mem_write(BUF + 0x148, &0.0_f32.to_le_bytes())
            .expect("advance");
        engine
            .mem_write(BUF + 0x150, &[0_u8; 8])
            .expect("zero offset");

        // Identity transform (DWRITE_MATRIX, 24 bytes).
        let transform = BUF + 0x160;
        engine
            .mem_write(
                transform,
                &[
                    1.0_f32.to_le_bytes(),
                    0.0_f32.to_le_bytes(),
                    0.0_f32.to_le_bytes(),
                    1.0_f32.to_le_bytes(),
                    0.0_f32.to_le_bytes(),
                    0.0_f32.to_le_bytes(),
                ]
                .concat(),
            )
            .expect("transform");

        // Factory2 overload: (run, transform, mode=5 NATURAL_SYMMETRIC,
        // measure=0, gridFit=0, antialias=0 CLEARTYPE, originX=0, originY=0,
        // out).
        let zero_bits = u64::from(0.0_f32.to_bits());
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFactory::Slot30",
                &[
                    factory,
                    run,
                    transform,
                    5,
                    0,
                    0,
                    0,
                    zero_bits,
                    zero_bits,
                    BUF + 0x180
                ],
            ),
            0
        );
        let analysis = read_u64(&mut engine, BUF + 0x180);
        assert_ne!(analysis, 0, "CreateGlyphRunAnalysis must return an object");

        // The matching texture type (mode 5 → CLEARTYPE_3x1, value 1)
        // reports ink; ALIASED_1x1 is 0, not the pre-SDK-guess 2.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteGlyphRunAnalysis::Slot3",
                &[analysis, 1, BUF + 0x1A0]
            ),
            0
        );
        let left = read_u32(&mut engine, BUF + 0x1A0) as i32;
        let top = read_u32(&mut engine, BUF + 0x1A4) as i32;
        let right = read_u32(&mut engine, BUF + 0x1A8) as i32;
        let bottom = read_u32(&mut engine, BUF + 0x1AC) as i32;
        assert!(
            right > left && bottom > top,
            "bounds {left}..{right} x {top}..{bottom} must be non-empty"
        );

        // The mismatched type (ALIASED_1x1 for a non-aliased mode) is empty.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteGlyphRunAnalysis::Slot3",
                &[analysis, 0, BUF + 0x1C0]
            ),
            0
        );
        assert_eq!(read_u64(&mut engine, BUF + 0x1C0), 0, "empty RECT is 0");

        // CreateAlphaTexture fills the whole rect with real coverage.
        let pixels = ((right - left) * (bottom - top)) as usize;
        let buffer_size = pixels * 3;
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteGlyphRunAnalysis::Slot4",
                &[
                    analysis,
                    1,
                    BUF + 0x1A0,
                    BUF + 0x200,
                    u64::try_from(buffer_size).expect("size")
                ],
            ),
            0
        );
        let mut texture = vec![0_u8; buffer_size];
        engine
            .mem_read(BUF + 0x200, &mut texture)
            .expect("read texture");
        assert!(
            texture.iter().any(|byte| *byte > 0),
            "the 'H' coverage must have ink"
        );
        // ClearType replicates coverage to all three channels.
        for triple in texture.chunks_exact(3) {
            assert_eq!(triple[0], triple[1]);
            assert_eq!(triple[1], triple[2]);
        }

        // A too-small buffer is rejected, not truncated.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteGlyphRunAnalysis::Slot4",
                &[
                    analysis,
                    1,
                    BUF + 0x1A0,
                    BUF + 0x200,
                    (buffer_size - 1) as u64
                ],
            ),
            super::E_NOT_SUFFICIENT_BUFFER
        );

        // Greyscale antialiasing (antialias=1) and aliased rendering (mode=1)
        // both answer ALIASED_1x1, one byte per pixel.
        for (mode, antialias) in [(5, 1), (1, 0)] {
            assert_eq!(
                call(
                    &mut engine,
                    &mut state,
                    "IDWriteFactory::Slot30",
                    &[
                        factory,
                        run,
                        transform,
                        mode,
                        0,
                        0,
                        antialias,
                        zero_bits,
                        zero_bits,
                        BUF + 0x180
                    ],
                ),
                0
            );
            let analysis = read_u64(&mut engine, BUF + 0x180);
            assert_eq!(
                call(
                    &mut engine,
                    &mut state,
                    "IDWriteGlyphRunAnalysis::Slot4",
                    &[
                        analysis,
                        0,
                        BUF + 0x1A0,
                        BUF + 0x200,
                        u64::try_from(pixels).expect("size")
                    ],
                ),
                0
            );
            let mut coverage = vec![0_u8; pixels];
            engine
                .mem_read(BUF + 0x200, &mut coverage)
                .expect("read texture");
            let expected: Vec<u8> = texture.iter().step_by(3).copied().collect();
            if mode == 5 {
                assert_eq!(coverage, expected);
            }
            assert!(coverage.iter().any(|byte| *byte > 0));
        }
    }
}
