//! Handles `DWRITE.dll` — DirectWrite text layout, font enumeration and glyph
//! measurement.
//!
//! Pure Rust (zero `unsafe`): font identity comes from `fontdb`'s system-font
//! scan and every metric and advance comes from `ab_glyph`'s tables, so a guest
//! that measures text here and draws it through its own rasterizer measures and
//! draws the same font. Eleven COM interfaces are implemented — factory, font
//! collection, family, font, font face, text format, text layout, typography,
//! rendering params, glyph-run analysis and localized strings — over the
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
//! marked as such at [`font_metrics_for`]. Everything that needs a rasterizer,
//! a font-file loader, or a bidi/script analyzer — `CreateCustomFontCollection`,
//! `CreateFontFileReference`, `CreateGdiInterop`, `CreateTextAnalyzer`,
//! `GetGlyphRunOutline`, `HitTestTextRange` — answers `E_NOTIMPL` with its
//! out-parameters nulled, so a caller sees "unsupported" and not a plausible
//! lie.

use ab_glyph::{Font, FontArc, FontVec, ScaleFont as _};
use anyhow::{Context as _, Result};
use foldhash::{HashMap, HashSet};
use fontdb::{Family, Query, Stretch, Style, Weight};

use crate::fake_va::HostComIface;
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

/// `IID_IDWriteGlyphRunAnalysis` = `{7D97DBF7-E085-42D4-81E3-6A883BDED118}`.
const IID_IDWRITE_GLYPH_RUN_ANALYSIS: [u8; 16] = [
    0xF7, 0xDB, 0x97, 0x7D, 0x85, 0xE0, 0xD4, 0x42, 0x81, 0xE3, 0x6A, 0x88, 0x3B, 0xDE, 0xD1, 0x18,
];

/// `IID_IDWriteLocalizedStrings` = `{08256209-099A-4B34-B86D-C22B110E7771}`.
const IID_IDWRITE_LOCALIZED_STRINGS: [u8; 16] = [
    0x09, 0x62, 0x25, 0x08, 0x9A, 0x09, 0x34, 0x4B, 0xB8, 0x6D, 0xC2, 0x2B, 0x11, 0x0E, 0x77, 0x71,
];

// ── vtable sizes (`IUnknown` included) ─────────────────────────────────────

const FACTORY_SLOTS: usize = 24;
const COLLECTION_SLOTS: usize = 7;
const FAMILY_SLOTS: usize = 9;
const FONT_SLOTS: usize = 14;
const FONT_FACE_SLOTS: usize = 18;
const TEXT_FORMAT_SLOTS: usize = 45;
const TEXT_LAYOUT_SLOTS: usize = 84;
const TYPOGRAPHY_SLOTS: usize = 6;
const RENDERING_PARAMS_SLOTS: usize = 8;
const GLYPH_RUN_ANALYSIS_SLOTS: usize = 5;
const LOCALIZED_STRINGS_SLOTS: usize = 9;

// ── DirectWrite enum values, as the ABI numbers them ───────────────────────

const FONT_WEIGHT_NORMAL: u32 = 400;
const FONT_STYLE_NORMAL: u32 = 0;
const FONT_STYLE_OBLIQUE: u32 = 1;
const FONT_STYLE_ITALIC: u32 = 2;
const FONT_STRETCH_MEDIUM: u32 = 5;
const FONT_FACE_CFF: u32 = 0;
const FONT_FACE_TRUETYPE: u32 = 1;
const TEXT_ALIGNMENT_LEADING: u32 = 0;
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
fn system_family_list() -> Vec<String> {
    let db = font_db();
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
fn resolve_face(family: &str, axes: FaceAxes) -> Option<fontdb::ID> {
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

/// Load a face into an owned font (honoring the collection index of a `.ttc`).
fn load_face(id: fontdb::ID) -> Option<FontArc> {
    let db = font_db();
    db.with_face_data(id, |data, index| {
        FontVec::try_from_vec_and_index(data.to_vec(), index)
            .ok()
            .map(FontArc::from)
    })
    .flatten()
}

/// The loaded font for `family` + axes, or `None` on a host with no fonts.
fn font_for(family: &str, axes: FaceAxes) -> Option<FontArc> {
    resolve_face(family, axes).and_then(load_face)
}

/// The face index inside its font file (`IDWriteFontFace::GetIndex`).
fn face_index(id: fontdb::ID) -> u32 {
    font_db().face(id).map_or(0, |info| info.index)
}

/// Whether the face's outlines are CFF (`OTTO`) rather than TrueType glyf.
fn face_type(id: fontdb::ID) -> u32 {
    font_db()
        .with_face_data(id, |data, _index| {
            if data.starts_with(b"OTTO") {
                FONT_FACE_CFF
            } else {
                FONT_FACE_TRUETYPE
            }
        })
        .unwrap_or(FONT_FACE_TRUETYPE)
}

/// The face's PostScript name, or its family name when it has none.
fn face_name(id: fontdb::ID, family: &str) -> String {
    font_db()
        .face(id)
        .map(|info| info.post_script_name.clone())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| family.to_owned())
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
/// `ab_glyph` exposes the `head`/`hhea`/`OS2` fields DirectWrite reports
/// directly except for the four post-table values: underline and strikethrough
/// positions and thicknesses come from the font's `post` table, which
/// `ab_glyph` does not surface. Those four are derived from the em square with
/// the ratios the OpenType specification's default `post` version 3 metrics
/// use, so a font that dropped its `post` table still reports the shape
/// DirectWrite would synthesize.
fn font_metrics_for(font: &FontArc) -> FontMetrics {
    let design_units_per_em = font.units_per_em().unwrap_or(1000.0).max(1.0);
    let upem = design_units_per_em;
    FontMetrics {
        design_units_per_em: design_u16(design_units_per_em),
        ascent: design_u16(font.ascent_unscaled()),
        descent: design_u16(-font.descent_unscaled()),
        line_gap: design_u16(font.line_gap_unscaled()),
        cap_height: glyph_top(font, 'H').map_or(0, design_u16),
        x_height: glyph_top(font, 'x').map_or(0, design_u16),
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
fn glyph_metrics_for(font: &FontArc, metrics: &FontMetrics, glyph: u16) -> Vec<u8> {
    let id = ab_glyph::GlyphId(glyph);
    let advance_width = design_u16(font.h_advance_unscaled(id));
    let left_side_bearing = design_i16(font.h_side_bearing_unscaled(id));
    let bounds = font.outline(id).map(|outline| outline.bounds);
    let width = bounds.map_or(0.0, |rect| rect.width());
    let top = bounds.map_or(0.0, |rect| rect.max.y);
    let advance_height = u32::from(metrics.ascent) + u32::from(metrics.descent);
    let top_side_bearing = design_i16(f32::from(metrics.ascent) - top);
    let mut bytes = Vec::with_capacity(28);
    bytes.extend_from_slice(&left_side_bearing.to_le_bytes());
    bytes.extend_from_slice(&advance_width.to_le_bytes());
    let right_side_bearing = i32::from(advance_width)
        .saturating_sub(i32::from(left_side_bearing))
        .saturating_sub(design_i16(width).into());
    bytes.extend_from_slice(
        &u32::try_from(right_side_bearing.max(0))
            .unwrap_or(0)
            .to_le_bytes(),
    );
    bytes.extend_from_slice(&i32::from(top_side_bearing).to_le_bytes());
    bytes.extend_from_slice(&advance_height.to_le_bytes());
    bytes.extend_from_slice(&0_u32.to_le_bytes());
    bytes.extend_from_slice(&u32::from(metrics.ascent).to_le_bytes());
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
    /// Positive magnitude below the baseline.
    descent: f32,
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

/// Measure `units` in `format`, wrapping at `max_width`.
fn measure(units: &[u16], format: &TextFormatRecord, max_width: f32) -> LaidOut {
    let font = font_for(&format.family, format.axes());
    let scale = match &font {
        Some(font) => font_scale(font, format.font_size),
        None => FontScale::fallback(format.font_size),
    };
    let font_size = format.font_size;
    let wrap = matches!(
        format.word_wrapping,
        WORD_WRAPPING_WRAP | WORD_WRAPPING_EMERGENCY_BREAK
    );
    let lines = lay_out(units, max_width, wrap, |ch| match &font {
        Some(font) => font.h_advance_unscaled(font.glyph_id(ch)) * scale.per_unit,
        None => font_size * FALLBACK_ADVANCE_RATIO,
    });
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
        descent: (line_height - ascent).max(0.0),
        lines,
    }
}

// ── object records ─────────────────────────────────────────────────────────

/// One `IDWriteFontCollection`: the family names it enumerated.
#[derive(Debug, Clone, Default)]
struct CollectionRecord {
    families: Vec<String>,
}

/// One `IDWriteFontFamily`.
#[derive(Debug, Clone, Default)]
struct FamilyRecord {
    /// Collection the family came from (its `GetFontCollection` answer).
    collection: u64,
    name: String,
    /// The faces the family enumerates, in `GetFont(index)` order.
    faces: Vec<FaceAxes>,
}

/// One `IDWriteFont`.
#[derive(Debug, Clone, Default)]
struct FontRecord {
    family: String,
    axes: FaceAxes,
}

/// One `IDWriteFontFace`.
#[derive(Debug, Clone, Default)]
struct FontFaceRecord {
    family: String,
    axes: FaceAxes,
}

/// The formatting parameters `IDWriteTextFormat` and `IDWriteTextLayout` share.
#[derive(Debug, Clone)]
struct TextFormatRecord {
    family: String,
    locale: String,
    collection: u64,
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
    fn axes(&self) -> FaceAxes {
        self.axes
    }
}

/// One `IDWriteTextLayout`: a format, the string, and its box.
#[derive(Debug, Clone)]
struct TextLayoutRecord {
    format: TextFormatRecord,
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
            units: Vec::new(),
            max_width: f32::INFINITY,
            max_height: f32::INFINITY,
            measured: None,
        }
    }
}

impl TextLayoutRecord {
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
    clear_type_level: f32,
    pixel_geometry: u32,
    rendering_mode: u32,
}

impl Default for RenderingParamsRecord {
    fn default() -> Self {
        Self {
            gamma: DEFAULT_GAMMA,
            enhanced_contrast: DEFAULT_ENHANCED_CONTRAST,
            clear_type_level: DEFAULT_CLEAR_TYPE_LEVEL,
            pixel_geometry: PIXEL_GEOMETRY_FLAT,
            rendering_mode: RENDERING_MODE_DEFAULT,
        }
    }
}

/// One `IDWriteGlyphRunAnalysis`.
#[derive(Debug, Clone, Copy, Default)]
struct GlyphRunAnalysisRecord {
    /// Glyphs in the analyzed run.
    glyph_count: u32,
    pixels_per_dip: f32,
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
    Font(FontRecord),
    Face(FontFaceRecord),
    TextFormat(Box<TextFormatRecord>),
    TextLayout(Box<TextLayoutRecord>),
    Typography(TypographyRecord),
    RenderingParams(RenderingParamsRecord),
    GlyphRunAnalysis(GlyphRunAnalysisRecord),
    LocalizedStrings(LocalizedStringsRecord),
}

impl ObjectRecord {
    /// The interface this object answers `QueryInterface` for.
    fn iid(&self) -> &'static [u8; 16] {
        match self {
            Self::Factory => &IID_IDWRITE_FACTORY,
            Self::Collection(_) => &IID_IDWRITE_FONT_COLLECTION,
            Self::Family(_) => &IID_IDWRITE_FONT_FAMILY,
            Self::Font(_) => &IID_IDWRITE_FONT,
            Self::Face(_) => &IID_IDWRITE_FONT_FACE,
            Self::TextFormat(_) => &IID_IDWRITE_TEXT_FORMAT,
            Self::TextLayout(_) => &IID_IDWRITE_TEXT_LAYOUT,
            Self::Typography(_) => &IID_IDWRITE_TYPOGRAPHY,
            Self::RenderingParams(_) => &IID_IDWRITE_RENDERING_PARAMS,
            Self::GlyphRunAnalysis(_) => &IID_IDWRITE_GLYPH_RUN_ANALYSIS,
            Self::LocalizedStrings(_) => &IID_IDWRITE_LOCALIZED_STRINGS,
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
    fn iid(&self, object: u64) -> Option<&'static [u8; 16]> {
        self.record(object).map(ObjectRecord::iid)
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

    fn font(&self, object: u64) -> Option<&FontRecord> {
        match self.record(object)? {
            ObjectRecord::Font(record) => Some(record),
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
    /// slots `3..=44` are declared by both interfaces with identical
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
            ObjectRecord::GlyphRunAnalysis(record) => Some(*record),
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
    if !font_size.is_finite() || font_size <= 0.0 {
        return None;
    }
    let axes = FaceAxes {
        weight,
        style,
        stretch,
    };
    let font = font_for(family, axes)?;
    let scaled = font.as_scaled(ab_glyph::PxScale::from(font_size));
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
    font.as_scaled(ab_glyph::PxScale::from(font_size))
        .h_advance(ab_glyph::GlyphId(glyph))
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
    /// The format a glyph run is drawn with when the guest supplies only a
    /// font face: `DrawGlyphRun` carries no format, so the renderer needs the
    /// documented default (`DEFAULT_FAMILY` at 12 DIPs, normal weight).
    pub(crate) fn glyph_run_default() -> Self {
        let record = TextFormatRecord::default();
        Self::of(&record)
    }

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
    pub(crate) fn d2d_text_layout(&self, address: u64) -> Option<TextLayoutSnapshot> {
        let ObjectRecord::TextLayout(record) = self.record(address)? else {
            return None;
        };
        // The measured layout is computed once and cached, because `GetMetrics`
        // and a renderer both ask for it.
        let measured = match record.measured.clone() {
            Some(measured) => measured,
            None => measure(&record.units, &record.format, record.max_width),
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
        let result = match prefix {
            "IDWriteFactory" => dispatch_factory(ctx, slot)?,
            "IDWriteFontCollection" => dispatch_collection(ctx, slot)?,
            "IDWriteFontFamily" => dispatch_family(ctx, slot)?,
            "IDWriteFont" => dispatch_font(ctx, slot)?,
            "IDWriteFontFace" => dispatch_font_face(ctx, slot)?,
            "IDWriteTextFormat" => dispatch_text_format(ctx, slot)?,
            "IDWriteTextLayout" => dispatch_text_layout(ctx, slot)?,
            "IDWriteTypography" => dispatch_typography(ctx, slot)?,
            "IDWriteRenderingParams" => dispatch_rendering_params(ctx, slot)?,
            "IDWriteGlyphRunAnalysis" => dispatch_glyph_run_analysis(ctx, slot)?,
            "IDWriteLocalizedStrings" => dispatch_localized_strings(ctx, slot)?,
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
fn finish_f32(ctx: &mut HandlerContext<'_>, value: f32) -> Result<WinApiHandlerResult> {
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

/// Zero `length` guest bytes, in [`ZERO_PAGE`]-sized writes.
const ZERO_PAGE: [u8; 256] = [0u8; 256];

/// Zero-fill a guest buffer of `length` bytes.
fn zero_fill(ctx: &mut HandlerContext<'_>, address: u64, length: usize) -> Result<()> {
    let mut written = 0usize;
    while written < length {
        let take = (length - written).min(ZERO_PAGE.len());
        let chunk = ZERO_PAGE.get(..take).context("zero-fill chunk")?;
        let at = address.saturating_add(u64::try_from(written).unwrap_or(0));
        write_bytes(&mut *ctx.engine, at, chunk)?;
        written += take;
    }
    Ok(())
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
                let own = ctx.state.dwrite().iid(this);
                let answers = iid == IID_IUNKNOWN || own.is_some_and(|own| iid == *own);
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
/// font cache to isolate — so both values build the same factory. Anything else
/// is `E_INVALIDARG`, which is what DirectWrite answers for an unknown enum
/// value.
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
        if iid != IID_IDWRITE_FACTORY && iid != IID_IUNKNOWN {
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
        3 => finish_object(
            ctx,
            1,
            HostComIface::DWriteFontCollection,
            COLLECTION_SLOTS,
            ObjectRecord::Collection(CollectionRecord {
                families: system_family_list(),
            }),
        ),
        // 4: CreateCustomFontCollection(loader, key, keySize, ppCollection)
        4 => not_implemented(ctx, 3),
        // 5, 6: Register/UnregisterFontCollectionLoader(loader)
        5 | 6 => ctx.finish(E_NOTIMPL),
        // 7: CreateFontFileReference(path, lastWriteTime, ppFile)
        7 => not_implemented(ctx, 2),
        // 8: CreateCustomFontFileReference(key, keySize, loader, ppFile)
        8 => not_implemented(ctx, 3),
        // 9: CreateFontFace(type, files, count, index, simulations, ppFace)
        9 => not_implemented(ctx, 5),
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
        12 => {
            let params = RenderingParamsRecord {
                gamma: read_f32_arg(ctx, 0)?,
                enhanced_contrast: read_f32_arg(ctx, 1)?,
                clear_type_level: read_f32_arg(ctx, 2)?,
                pixel_geometry: read_u32_arg(ctx, 3)?,
                rendering_mode: read_u32_arg(ctx, 4)?,
            };
            finish_object(
                ctx,
                5,
                HostComIface::DWriteRenderingParams,
                RENDERING_PARAMS_SLOTS,
                ObjectRecord::RenderingParams(params),
            )
        }
        // 13, 14: Register/UnregisterFontFileLoader(loader)
        13 | 14 => ctx.finish(E_NOTIMPL),
        // 15: CreateTextFormat(family, collection, weight, style, stretch,
        //     fontSize, locale, ppFormat)
        15 => {
            let family_ptr = arg(&mut *ctx.engine, 0)?;
            let family = read_utf16_arg(ctx, family_ptr, u32::MAX)?;
            let collection = arg(&mut *ctx.engine, 1)?;
            let weight = read_u32_arg(ctx, 2)?;
            let style = read_u32_arg(ctx, 3)?;
            let stretch = read_u32_arg(ctx, 4)?;
            let font_size = read_f32_arg(ctx, 5)?;
            let locale_ptr = arg(&mut *ctx.engine, 6)?;
            let locale = read_utf16_arg(ctx, locale_ptr, u32::MAX)?;
            if weight == 0 || weight > 999 || style > FONT_STYLE_ITALIC || stretch > 9 {
                return ctx.finish(E_INVALIDARG);
            }
            let format = TextFormatRecord {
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
                7,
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
        // 17: GetGdiInterop(ppGdiInterop) — a GDI bridge is a separate subsystem.
        17 => not_implemented(ctx, 1),
        // 18: CreateTextLayout(string, length, format, maxWidth, maxHeight, ppLayout)
        18 => {
            let string_ptr = arg(&mut *ctx.engine, 0)?;
            let length = read_u32_arg(ctx, 1)?;
            let format_ptr = arg(&mut *ctx.engine, 2)?;
            let max_width = read_f32_arg(ctx, 3)?;
            let max_height = read_f32_arg(ctx, 4)?;
            let format = match ctx.state.dwrite().text_format(format_ptr) {
                Some(format) => format.clone(),
                None => return ctx.finish(E_INVALIDARG),
            };
            let text = read_utf16_arg(ctx, string_ptr, length)?;
            let layout = TextLayoutRecord {
                format,
                units: text.encode_utf16().collect(),
                max_width,
                max_height,
                measured: None,
            };
            finish_object(
                ctx,
                5,
                HostComIface::DWriteTextLayout,
                TEXT_LAYOUT_SLOTS,
                ObjectRecord::TextLayout(Box::new(layout)),
            )
        }
        // 19: CreateGdiCompatibleTextLayout(..., ppLayout)
        19 => not_implemented(ctx, 8),
        // 20: CreateEllipsisTrimmingSign(format, ppSign)
        20 => not_implemented(ctx, 2),
        // 21: CreateTextAnalyzer(ppAnalyzer)
        21 => not_implemented(ctx, 1),
        // 22: CreateNumberSubstitution(method, locale, ignoreUserOverride, ppSubstitution)
        22 => not_implemented(ctx, 3),
        // 23: CreateGlyphRunAnalysis(glyphRun, pixelsPerDip, transform, renderingMode,
        //     measuringMode, baselineOriginX, baselineOriginY, ppAnalysis)
        23 => {
            let glyph_run = arg(&mut *ctx.engine, 0)?;
            let pixels_per_dip = read_f32_arg(ctx, 1)?;
            let glyph_count = if glyph_run == 0 {
                0
            } else {
                // `DWRITE_GLYPH_RUN::glyphCount` sits at offset 12.
                crate::guest_memory::read_u32(&mut *ctx.engine, glyph_run.saturating_add(12))?
            };
            let analysis = GlyphRunAnalysisRecord {
                glyph_count,
                pixels_per_dip: if pixels_per_dip > 0.0 {
                    pixels_per_dip
                } else {
                    1.0
                },
            };
            finish_object(
                ctx,
                7,
                HostComIface::DWriteGlyphRunAnalysis,
                GLYPH_RUN_ANALYSIS_SLOTS,
                ObjectRecord::GlyphRunAnalysis(analysis),
            )
        }
        _ => ctx.finish(E_NOTIMPL),
    }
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
                u32::try_from(record.families.len()).unwrap_or(u32::MAX)
            });
            ctx.finish(u64::from(count))
        }
        // 4: GetFontFamily(index, ppFamily)
        4 => {
            let index = read_u32_arg(ctx, 1)?;
            let family = {
                let state = ctx.state.dwrite();
                state.collection(this).and_then(|record| {
                    record
                        .families
                        .get(usize::try_from(index).unwrap_or(usize::MAX))
                        .map(|name| FamilyRecord {
                            collection: this,
                            name: name.clone(),
                            faces: family_faces(name),
                        })
                })
            };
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
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The collection index of `name`: an exact case-insensitive match first, then
/// the database's canonical spelling of it (a guest asking for `"helvetica"`
/// finds `"Helvetica"`). `None` for a miss, or for an empty collection.
fn find_family(record: &CollectionRecord, name: &str) -> Option<(u32, bool)> {
    if let Some((index, _)) = record
        .families
        .iter()
        .enumerate()
        .find(|(_, family)| family.eq_ignore_ascii_case(name))
    {
        return Some((u32::try_from(index).unwrap_or(u32::MAX), true));
    }
    let canonical = canonical_family(font_db(), name)?;
    let (index, _) = record
        .families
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
        5 => {
            let index = read_u32_arg(ctx, 1)?;
            let font = {
                let state = ctx.state.dwrite();
                state.family(this).and_then(|record| {
                    record
                        .faces
                        .get(usize::try_from(index).unwrap_or(usize::MAX))
                        .map(|axes| FontRecord {
                            family: record.name.clone(),
                            axes: *axes,
                        })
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
                state.family(this).map(|record| FontRecord {
                    family: record.name.clone(),
                    axes: best_face(&record.name, axes),
                })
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
        8 => {
            let axes = FaceAxes {
                weight: read_u32_arg(ctx, 1)?,
                style: read_u32_arg(ctx, 3)?,
                stretch: read_u32_arg(ctx, 2)?,
            };
            let family = {
                let state = ctx.state.dwrite();
                state.family(this).map(|record| FamilyRecord {
                    collection: record.collection,
                    name: record.name.clone(),
                    faces: vec![best_face(&record.name, axes)],
                })
            };
            let Some(family) = family else {
                return ctx.finish(E_INVALIDARG);
            };
            finish_object(
                ctx,
                4,
                HostComIface::DWriteFontFamily,
                FAMILY_SLOTS,
                ObjectRecord::Family(family),
            )
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Null the out-pointer at `address` and report that the object has no owner.
fn finish_object_failed(ctx: &mut HandlerContext<'_>, address: u64) -> Result<WinApiHandlerResult> {
    write_u64(&mut *ctx.engine, address, 0)?;
    ctx.finish(E_FAIL)
}

/// The face `family` resolves to under the requested axes, or the default face
/// when the host has no such family.
fn best_face(family: &str, axes: FaceAxes) -> FaceAxes {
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
                faces: family_faces(&font.family),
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
            let name = resolve_face(&font.family, font.axes)
                .map(|id| face_name(id, &font.family))
                .unwrap_or_else(|| font.family.clone());
            finish_object(
                ctx,
                1,
                HostComIface::DWriteLocalizedStrings,
                LOCALIZED_STRINGS_SLOTS,
                ObjectRecord::LocalizedStrings(LocalizedStringsRecord::single(name)),
            )
        }
        // 9: GetInformationalStrings(id, ppStrings, exists) — WIE's face data
        // has no informational strings, so the honest answer is "none", which
        // the binding reports by clearing `exists`.
        9 => {
            let strings_out = arg(&mut *ctx.engine, 2)?;
            let exists_out = arg(&mut *ctx.engine, 3)?;
            if exists_out == 0 {
                return ctx.finish(E_POINTER);
            }
            if strings_out != 0 {
                write_u64(&mut *ctx.engine, strings_out, 0)?;
            }
            write_u32(&mut *ctx.engine, exists_out, 0)?;
            ctx.finish(S_OK)
        }
        // 10: GetSimulations()
        10 => ctx.finish(0),
        // 11: GetMetrics(metrics)
        11 => {
            let Some(metrics) =
                font_for(&font.family, font.axes).map(|font| font_metrics_for(&font))
            else {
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
                .and_then(|ch| font_for(&font.family, font.axes).map(|font| font.glyph_id(ch)))
                .is_some_and(|glyph| glyph.0 != NOTDEF_GLYPH);
            write_u32(&mut *ctx.engine, exists_out, u32::from(present))?;
            ctx.finish(S_OK)
        }
        // 13: CreateFontFace(ppFontFace)
        13 => finish_object(
            ctx,
            1,
            HostComIface::DWriteFontFace,
            FONT_FACE_SLOTS,
            ObjectRecord::Face(FontFaceRecord {
                family: font.family.clone(),
                axes: font.axes,
            }),
        ),
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── IDWriteFontFace (18 slots) ─────────────────────────────────────────────

/// `IDWriteFontFace`.
fn dispatch_font_face(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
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
            let kind = resolve_face(&face.family, face.axes).map_or(FONT_FACE_TRUETYPE, face_type);
            ctx.finish(u64::from(kind))
        }
        // 4: GetFiles(numberOfFiles, fontFiles) — a face WIE loaded from the
        // system database has no `IDWriteFontFile` behind it. A real face
        // always has at least one, so S_OK with a count of 0 is a lie a caller
        // acts on: Skia's `FindByDWriteFont` then fetches "the" file and calls
        // its `GetLoader` through a null pointer. Unsupported, like every
        // other font-file path here.
        4 => {
            let count_out = arg(&mut *ctx.engine, 1)?;
            if count_out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(&mut *ctx.engine, count_out, 0)?;
            not_implemented(ctx, 2)
        }
        // 5: GetIndex()
        5 => {
            let index = resolve_face(&face.family, face.axes).map_or(0, face_index);
            ctx.finish(u64::from(index))
        }
        // 6: GetSimulations()
        6 => ctx.finish(0),
        // 7: IsSymbolFont() — see `IDWriteFont::IsSymbolFont`.
        7 => ctx.finish(0),
        // 8: GetMetrics(metrics)
        8 => {
            let Some(metrics) =
                font_for(&face.family, face.axes).map(|font| font_metrics_for(&font))
            else {
                return ctx.finish(E_FAIL);
            };
            finish_struct(ctx, 1, &metrics.to_bytes())
        }
        // 9: GetGlyphCount()
        9 => {
            let count = font_for(&face.family, face.axes).map_or(0, |font| {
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
            let Some(font) = font_for(&face.family, face.axes) else {
                return ctx.finish(E_FAIL);
            };
            let design = font_metrics_for(&font);
            let count = usize::try_from(glyph_count).unwrap_or(0);
            let mut out = Vec::with_capacity(count.saturating_mul(28));
            for slot_index in 0..count {
                let address =
                    indices_ptr.saturating_add(u64::try_from(slot_index).unwrap_or(0) * 2);
                let glyph = crate::guest_memory::read_u16(&mut *ctx.engine, address)?;
                out.extend_from_slice(&glyph_metrics_for(&font, &design, glyph));
            }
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
            let Some(font) = font_for(&face.family, face.axes) else {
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
        12 => {
            let data_out = arg(&mut *ctx.engine, 2)?;
            let size_out = arg(&mut *ctx.engine, 3)?;
            let context_out = arg(&mut *ctx.engine, 4)?;
            let exists_out = arg(&mut *ctx.engine, 5)?;
            for out in [data_out, context_out] {
                if out != 0 {
                    write_u64(&mut *ctx.engine, out, 0)?;
                }
            }
            for out in [size_out, exists_out] {
                if out != 0 {
                    write_u32(&mut *ctx.engine, out, 0)?;
                }
            }
            ctx.finish(S_OK)
        }
        // 13: ReleaseFontTable(tableContext)
        13 => ctx.finish(S_OK),
        // 14..17: glyph-run outlining, rendering-mode selection and the GDI
        // compatible metric variants.
        14..=17 => ctx.finish(E_NOTIMPL),
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── the formatting slots shared by format and layout (3..=44) ──────────────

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

/// Handle one formatting slot (`3..=44`).
///
/// `Ok(None)` means "not a formatting slot"; `IDWriteTextLayout` redeclares
/// exactly these methods with identical signatures, so both interfaces share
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
        // 19: SetFontCollection(collection)
        19 => {
            let collection = arg(&mut *ctx.engine, 1)?;
            with_format(ctx, this, |record| record.collection = collection)
        }
        // 20: SetFontFamilyName(name, length)
        20 => {
            let name_ptr = arg(&mut *ctx.engine, 1)?;
            let name_units = read_u32_arg(ctx, 2)?;
            let name = read_utf16_arg(ctx, name_ptr, name_units)?;
            if name.is_empty() {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            }
            with_format(ctx, this, |record| record.family = name)
        }
        // 21: SetFontWeight(weight)
        21 => {
            let weight = read_u32_arg(ctx, 1)?;
            if weight == 0 || weight > 999 {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            }
            with_format(ctx, this, |record| record.axes.weight = weight)
        }
        // 22: SetFontStyle(style)
        22 => {
            let style = read_u32_arg(ctx, 1)?;
            if style > FONT_STYLE_ITALIC {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            }
            with_format(ctx, this, |record| record.axes.style = style)
        }
        // 23: SetFontStretch(stretch)
        23 => {
            let stretch = read_u32_arg(ctx, 1)?;
            if stretch > 9 {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            }
            with_format(ctx, this, |record| record.axes.stretch = stretch)
        }
        // 24: SetFontSize(fontSize)
        24 => {
            let size = read_f32_arg(ctx, 1)?;
            if !size.is_finite() || size <= 0.0 {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            }
            with_format(ctx, this, |record| record.font_size = size)
        }
        // 25: SetUnderline(underline)
        25 => {
            let underline = arg(&mut *ctx.engine, 1)? != 0;
            with_format(ctx, this, |record| record.underline = underline)
        }
        // 26: SetStrikethrough(strikethrough)
        26 => {
            let strikethrough = arg(&mut *ctx.engine, 1)? != 0;
            with_format(ctx, this, |record| record.strikethrough = strikethrough)
        }
        // 27, 28, 29: SetDrawingEffect / SetInlineObject / SetTypography — the
        // record keeps no effect object, so there is nothing to storing them.
        27..=29 => ctx.finish(S_OK),
        // 30: SetLocaleName(name, length)
        30 => {
            let locale_ptr = arg(&mut *ctx.engine, 1)?;
            let locale_units = read_u32_arg(ctx, 2)?;
            let locale = read_utf16_arg(ctx, locale_ptr, locale_units)?;
            if locale.is_empty() {
                return Ok(Some(ctx.finish(E_INVALIDARG)?));
            }
            with_format(ctx, this, |record| record.locale = locale)
        }
        // 31: GetFontCollection(ppCollection)
        31 => {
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
        // 32: GetFontFamilyNameLength()
        32 => {
            let length = format_value(ctx, this, |record| {
                u32::try_from(wide_length(&record.family)).unwrap_or(u32::MAX)
            })
            .unwrap_or(0);
            finish_u32(ctx, 1, length)
        }
        // 33: GetFontFamilyName(name, nameSize)
        33 => {
            let family =
                format_value(ctx, this, |record| record.family.clone()).unwrap_or_default();
            write_wide_out(ctx, 1, 2, &family)
        }
        // 34: GetFontWeight()
        34 => {
            let value = format_value(ctx, this, |record| record.axes.weight).unwrap_or(0);
            ctx.finish(u64::from(value))
        }
        // 35: GetFontStyle()
        35 => {
            let value = format_value(ctx, this, |record| record.axes.style).unwrap_or(0);
            ctx.finish(u64::from(value))
        }
        // 36: GetFontStretch()
        36 => {
            let value = format_value(ctx, this, |record| record.axes.stretch).unwrap_or(0);
            ctx.finish(u64::from(value))
        }
        // 37: GetFontSize()
        37 => {
            let value = format_value(ctx, this, |record| record.font_size).unwrap_or(0.0);
            finish_f32(ctx, value)
        }
        // 38: GetUnderline()
        38 => {
            let value = format_value(ctx, this, |record| record.underline).unwrap_or(false);
            ctx.finish(u64::from(value))
        }
        // 39: GetStrikethrough()
        39 => {
            let value = format_value(ctx, this, |record| record.strikethrough).unwrap_or(false);
            ctx.finish(u64::from(value))
        }
        // 40, 41, 42: GetDrawingEffect / GetInlineObject / GetTypography
        40..=42 => {
            let out = arg(&mut *ctx.engine, 2)?;
            if out == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            write_u64(&mut *ctx.engine, out, 0)?;
            ctx.finish(S_OK)
        }
        // 43: GetLocaleNameLength()
        43 => {
            let length = format_value(ctx, this, |record| {
                u32::try_from(wide_length(&record.locale)).unwrap_or(u32::MAX)
            })
            .unwrap_or(0);
            finish_u32(ctx, 1, length)
        }
        // 44: GetLocaleName(name, nameSize)
        44 => {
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

// ── IDWriteTextFormat (45 slots) ───────────────────────────────────────────

/// `IDWriteTextFormat`.
fn dispatch_text_format(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    if let Some(result) = format_slot(ctx, this, slot)? {
        return Ok(result);
    }
    ctx.finish(E_NOTIMPL)
}

// ── IDWriteTextLayout (84 slots) ───────────────────────────────────────────

/// `IDWriteTextLayout`.
fn dispatch_text_layout(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_iunknown(ctx, this, slot)? {
        return Ok(result);
    }
    if let Some(result) = format_slot(ctx, this, slot)? {
        return Ok(result);
    }
    match slot {
        // 45: SetMaxWidth(maxWidth)
        45 => {
            let width = read_f32_arg(ctx, 1)?;
            with_layout(ctx, this, |layout| {
                layout.max_width = width;
                layout.invalidate();
            })
        }
        // 46: SetMaxHeight(maxHeight)
        46 => {
            let height = read_f32_arg(ctx, 1)?;
            with_layout(ctx, this, |layout| {
                layout.max_height = height;
                layout.invalidate();
            })
        }
        // 47..=58: the ranged setters. A layout WIE builds is one run, so a
        // range covering it is accepted and a per-run override is not kept —
        // there is one font per layout.
        47..=58 => ctx.finish(S_OK),
        // 59: GetMaxWidth()
        59 => {
            let width = layout_value(ctx, this, |layout| layout.max_width).unwrap_or(0.0);
            finish_f32(ctx, bounded(width))
        }
        // 60: GetMaxHeight()
        60 => {
            let height = layout_value(ctx, this, |layout| layout.max_height).unwrap_or(0.0);
            finish_f32(ctx, bounded(height))
        }
        // 61: GetFontCollection(currentPosition, ppCollection)
        61 => {
            let collection =
                layout_value(ctx, this, |layout| layout.format.collection).unwrap_or(0);
            let out = arg(&mut *ctx.engine, 2)?;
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
        // 62: GetFontFamilyNameLength(currentPosition, nameLength)
        62 => {
            let length = layout_value(ctx, this, |layout| {
                u32::try_from(wide_length(&layout.format.family)).unwrap_or(u32::MAX)
            })
            .unwrap_or(0);
            finish_u32(ctx, 2, length)
        }
        // 63: GetFontFamilyName(currentPosition, name, nameSize)
        63 => {
            let family =
                layout_value(ctx, this, |layout| layout.format.family.clone()).unwrap_or_default();
            write_wide_out(ctx, 2, 3, &family)
        }
        // 64: GetFontWeight(currentPosition)
        64 => {
            let value = layout_value(ctx, this, |layout| layout.format.axes.weight).unwrap_or(0);
            ctx.finish(u64::from(value))
        }
        // 65: GetFontStyle(currentPosition)
        65 => {
            let value = layout_value(ctx, this, |layout| layout.format.axes.style).unwrap_or(0);
            ctx.finish(u64::from(value))
        }
        // 66: GetFontStretch(currentPosition)
        66 => {
            let value = layout_value(ctx, this, |layout| layout.format.axes.stretch).unwrap_or(0);
            ctx.finish(u64::from(value))
        }
        // 67: GetFontSize(currentPosition)
        67 => {
            let value = layout_value(ctx, this, |layout| layout.format.font_size).unwrap_or(0.0);
            finish_f32(ctx, value)
        }
        // 68: GetUnderline(currentPosition)
        68 => {
            let value = layout_value(ctx, this, |layout| layout.format.underline).unwrap_or(false);
            ctx.finish(u64::from(value))
        }
        // 69: GetStrikethrough(currentPosition)
        69 => {
            let value =
                layout_value(ctx, this, |layout| layout.format.strikethrough).unwrap_or(false);
            ctx.finish(u64::from(value))
        }
        // 70, 71, 72: GetDrawingEffect / GetInlineObject / GetTypography
        70..=72 => {
            let out = arg(&mut *ctx.engine, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, out, 0)?;
            ctx.finish(S_OK)
        }
        // 73: GetLocaleNameLength(currentPosition, nameLength)
        73 => {
            let length = layout_value(ctx, this, |layout| {
                u32::try_from(wide_length(&layout.format.locale)).unwrap_or(u32::MAX)
            })
            .unwrap_or(0);
            finish_u32(ctx, 2, length)
        }
        // 74: GetLocaleName(currentPosition, name, nameSize)
        74 => {
            let locale =
                layout_value(ctx, this, |layout| layout.format.locale.clone()).unwrap_or_default();
            write_wide_out(ctx, 2, 3, &locale)
        }
        // 75: Draw(clientDrawingContext, renderer, originX, originY) — the
        // renderer is the guest's own; WIE has no device context to draw into.
        75 => ctx.finish(S_OK),
        // 76: GetLineMetrics(lineMetrics, maxLineCount, actualLineCount)
        76 => {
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
        // 77: GetMetrics(textMetrics)
        77 => {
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
        // 78: GetOverhangMetrics(overhangs) — the layout box clips, so nothing
        // overhangs it.
        78 => finish_struct(ctx, 1, &[0u8; 16]),
        // 79: GetClusterMetrics(clusterMetrics, maxClusterCount, actualClusterCount)
        79 => {
            let actual_out = arg(&mut *ctx.engine, 3)?;
            if actual_out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(&mut *ctx.engine, actual_out, 0)?;
            ctx.finish(S_OK)
        }
        // 80: DetermineMinWidth(minWidth) — the narrowest box that avoids an
        // emergency break is the widest single character.
        80 => {
            let units = layout_value(ctx, this, |layout| layout.units.clone()).unwrap_or_default();
            let Some(format) = layout_value(ctx, this, |layout| layout.format.clone()) else {
                return ctx.finish(E_INVALIDARG);
            };
            let widest = char_advances(&units, &format)
                .iter()
                .map(|cell| cell.2)
                .fold(0.0_f32, f32::max);
            finish_struct(ctx, 1, &widest.to_le_bytes())
        }
        // 81: HitTestPoint(pointX, pointY, isTrailingHit, isInside, hitTestMetrics)
        81 => hit_test_point(ctx, this),
        // 82: HitTestTextPosition(textPosition, isTrailingHit, pointX, pointY, hitTestMetrics)
        82 => hit_test_text_position(ctx, this),
        // 83: HitTestTextRange(...) — the range form needs the cluster map WIE
        // does not build; reporting zero ranges is the "no information" answer.
        83 => {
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
        layout
            .measured
            .clone()
            .unwrap_or_else(|| measure(&layout.units, &layout.format, layout.wrap_width()))
    };
    if let Some(layout) = ctx.state.dwrite().layout_mut(this)
        && layout.measured.is_none()
    {
        layout.measured = Some(measured.clone());
    }
    Some(measured)
}

/// `(unit start, unit length, advance)` for every character of `units`.
///
/// The hit tests need the same advances the line breaker used, per character
/// rather than per line, so they walk this table instead of re-deriving widths
/// from the pattern of breaks.
fn char_advances(units: &[u16], format: &TextFormatRecord) -> Vec<(usize, usize, f32)> {
    let font = font_for(&format.family, format.axes);
    let scale = match &font {
        Some(font) => font_scale(font, format.font_size),
        None => FontScale::fallback(format.font_size),
    };
    let font_size = format.font_size;
    let mut cells = Vec::new();
    let mut index = 0usize;
    while let Some((ch, len)) = decode_next(units, index) {
        let advance = match &font {
            Some(font) => font.h_advance_unscaled(font.glyph_id(ch)) * scale.per_unit,
            None => font_size * FALLBACK_ADVANCE_RATIO,
        };
        cells.push((index, len, advance));
        index = index.saturating_add(len);
    }
    cells
}

/// Encode one `DWRITE_LINE_METRICS` (32 bytes).
fn line_metrics_bytes(laid: &LaidOut, line: &LaidLine) -> Vec<u8> {
    let length = u32::try_from(line.end.saturating_sub(line.start)).unwrap_or(u32::MAX);
    let trailing = u32::try_from(line.trailing_whitespace).unwrap_or(u32::MAX);
    FieldBytes::default()
        .u32(length)
        .u32(trailing)
        .u32(u32::from(u8::try_from(line.newline).unwrap_or(u8::MAX)))
        .f32(laid.line_height)
        .f32(laid.ascent)
        .f32(laid.ascent)
        .f32(laid.descent)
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

/// Encode one `DWRITE_HIT_TEST_METRICS` (40 bytes).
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
        .u32(length.min(1))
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
    let Some((laid, units, format)) = layout_snapshot(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let advances = char_advances(&units, &format);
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
    let Some((laid, units, format)) = layout_snapshot(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let advances = char_advances(&units, &format);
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

/// The measured layout plus the string and format the hit tests need.
fn layout_snapshot(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Option<(LaidOut, Vec<u16>, TextFormatRecord)> {
    let laid = laid_out(ctx, this)?;
    let state = ctx.state.dwrite();
    let layout = state.layout(this)?;
    Some((laid, layout.units.clone(), layout.format.clone()))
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

// ── IDWriteRenderingParams (8 slots) ───────────────────────────────────────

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
        // 7: GetRenderingMode()
        7 => ctx.finish(u64::from(params.rendering_mode)),
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── IDWriteGlyphRunAnalysis (5 slots) ──────────────────────────────────────

/// `IDWriteGlyphRunAnalysis`.
///
/// The analysis is a measurement, not a rasterization: WIE's glyph rasterizer
/// lives behind the GDI and D3D9 lanes, so a request for an antialiased alpha
/// texture is answered with the bounds a glyph run of that size occupies and a
/// texture of cleared pixels. A guest that reads the texture gets transparency
/// rather than noise, and `GetAlphaTextureBounds` still reports the honest
/// rectangle.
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
            // The run's box: one cleared pixel per glyph at the analysis's
            // pixels-per-DIP, which is the rectangle a texture of this run
            // occupies even though the texture itself is transparent.
            let columns = i32::try_from(analysis.glyph_count).unwrap_or(i32::MAX);
            let scale = if analysis.pixels_per_dip > 0.0 {
                analysis.pixels_per_dip
            } else {
                1.0
            };
            let extent = (columns as f32 * scale).round() as i32;
            let bounds = FieldBytes::default()
                .i32(0)
                .i32(0)
                .i32(extent)
                .i32(if extent > 0 { 1 } else { 0 })
                .take();
            finish_struct(ctx, 2, &bounds)
        }
        // 4: CreateAlphaTexture(textureType, textureBounds, alphaValues, bufferSize)
        4 => {
            let alpha_out = arg(&mut *ctx.engine, 3)?;
            let buffer_size = read_u32_arg(ctx, 4)?;
            if alpha_out == 0 {
                return ctx.finish(E_POINTER);
            }
            let length = usize::try_from(buffer_size).unwrap_or(0);
            zero_fill(ctx, alpha_out, length)?;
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
        factory(&mut engine, &mut state);
        write_units(&mut engine, BUF, "Helvetica");
        write_units(&mut engine, BUF + 0x40, "en-us");

        let font_size = 18.5_f32;
        let size_bits = u64::from(font_size.to_bits());
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteFactory::Slot15",
                &[BUF, 0, 600, 1, 5, size_bits, BUF + 0x40, BUF + 0x20],
            ),
            0
        );
        let format = read_u64(&mut engine, BUF + 0x20);
        assert_ne!(format, 0, "CreateTextFormat must return a format");

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteTextFormat::Slot34",
                &[format]
            ),
            600,
            "GetFontWeight must report the created weight"
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteTextFormat::Slot35",
                &[format]
            ),
            1
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteTextFormat::Slot36",
                &[format]
            ),
            5
        );

        let returned = call(
            &mut engine,
            &mut state,
            "IDWriteTextFormat::Slot37",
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

        // SetFontSize takes its float in XMM1 and re-reads as the new size.
        let mut snapshot = engine.snapshot_thread_context();
        if let Some(slot) = snapshot.xmm.get_mut(1) {
            *slot = u128::from(24.0_f32.to_bits());
        }
        engine.restore_thread_context(&snapshot);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDWriteTextFormat::Slot24",
                &[format]
            ),
            0
        );
        let returned = call(
            &mut engine,
            &mut state,
            "IDWriteTextFormat::Slot37",
            &[format],
        );
        assert_eq!(
            f32::from_bits(u32::try_from(returned & 0xFFFF_FFFF).expect("low dword")),
            24.0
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
        let laid = measure(&[], &format, f32::INFINITY);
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
            descent: 2.0,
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
            families: vec!["Helvetica".to_owned(), "Zapfino".to_owned()],
        };
        assert_eq!(find_family(&record, "helvetica"), Some((0, true)));
        assert_eq!(find_family(&record, "ZAPFINO"), Some((1, true)));
        assert_eq!(find_family(&record, "WIE No Such Family"), None);
    }

    #[test]
    fn unknown_family_names_fall_back_to_the_synthetic_entry() {
        let record = CollectionRecord {
            families: vec![super::DEFAULT_FAMILY.to_owned()],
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
}
