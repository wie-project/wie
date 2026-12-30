//! Minimal in-memory TrueType font for Windows' `Segoe Fluent Icons` and
//! `Segoe MDL2 Assets` window-caption glyphs.
//!
//! Browsers (Firefox) and UI frameworks draw the Windows titlebar buttons from
//! Private Use Area codepoints in those two families, which macOS does not
//! ship. Without them, every caption button renders as a `.notdef` box.

/// Build a valid TrueType font claiming `family` with outlines for the Windows
/// titlebar caption icons (`U+E8BB` close, `U+E921` minimize, `U+E922`
/// maximize, `U+E923` restore, plus `U+E711`/`U+E738` aliases).
pub(crate) fn build_ttf(family: &str) -> Vec<u8> {
    const UPEM: u16 = 1000;
    const ASCENT: i16 = 900;
    const DESCENT: i16 = -100;

    // Glyph 0 is `.notdef` (empty); glyphs 1..=4 are close, minimize, maximize, restore.
    let glyphs: [Vec<Vec<(i16, i16)>>; 5] = [
        vec![],
        close_contours(),
        minimize_contours(),
        maximize_contours(),
        restore_contours(),
    ];

    // Sorted (codepoint, glyph_id) pairs for cmap format 4.
    let cmap_entries: &[(u16, u16)] = &[
        (0xE711, 1), // Cancel -> Close
        (0xE738, 2), // Remove -> Minimize
        (0xE8BB, 1), // ChromeClose
        (0xE921, 2), // ChromeMinimize
        (0xE922, 3), // ChromeMaximize
        (0xE923, 4), // ChromeRestore
        (0xEF2C, 1), // ChromeCloseContrast
        (0xEF2D, 2), // ChromeMinimizeContrast
        (0xEF2E, 3), // ChromeMaximizeContrast
        (0xEF2F, 4), // ChromeRestoreContrast
    ];

    let (glyf, loca) = build_glyf_loca(&glyphs);
    let head = build_head(UPEM);
    let hhea = build_hhea(ASCENT, DESCENT, glyphs.len() as u16);
    let maxp = build_maxp(&glyphs);
    let os2 = build_os2(ASCENT, DESCENT, cmap_entries);
    let hmtx = build_hmtx(UPEM, glyphs.len());
    let cmap = build_cmap(cmap_entries);
    let name = build_name(family);
    let post = build_post();

    let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"OS/2", os2),
        (*b"cmap", cmap),
        (*b"glyf", glyf),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"name", name),
        (*b"post", post),
    ];
    tables.sort_by_key(|(tag, _)| *tag);
    assemble_sfnt(&tables)
}

/// Clockwise rectangle (filled in TrueType).
fn rect_cw(x0: i16, y0: i16, x1: i16, y1: i16) -> Vec<(i16, i16)> {
    vec![(x0, y0), (x0, y1), (x1, y1), (x1, y0)]
}

/// Counter-clockwise rectangle (hole in TrueType).
fn rect_ccw(x0: i16, y0: i16, x1: i16, y1: i16) -> Vec<(i16, i16)> {
    vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
}

/// `U+E921` ChromeMinimize: thin horizontal line centered vertically.
fn minimize_contours() -> Vec<Vec<(i16, i16)>> {
    vec![rect_cw(100, 410, 900, 490)]
}

/// `U+E922` ChromeMaximize: hollow square.
fn maximize_contours() -> Vec<Vec<(i16, i16)>> {
    vec![rect_cw(100, 50, 900, 850), rect_ccw(180, 130, 820, 770)]
}

/// `U+E923` ChromeRestore: front hollow square plus top-right back frame.
fn restore_contours() -> Vec<Vec<(i16, i16)>> {
    vec![
        // Front window
        rect_cw(100, 50, 740, 690),
        rect_ccw(180, 130, 660, 610),
        // Back window top bar + right bar (clockwise L-shape)
        vec![
            (260, 690),
            (260, 850),
            (900, 850),
            (900, 210),
            (740, 210),
            (740, 290),
            (820, 290),
            (820, 770),
            (340, 770),
            (340, 690),
        ],
    ]
}

/// `U+E8BB` ChromeClose: diagonal X (single clockwise 12-vertex polygon).
fn close_contours() -> Vec<Vec<(i16, i16)>> {
    // Center (500, 450), arm half-span 370, stroke half-width 45 (dx ≈ 64 along axes).
    let (cx, cy, s, d) = (500_i16, 450_i16, 370_i16, 56_i16);
    vec![vec![
        (cx - s + d, cy + s),
        (cx, cy + d),
        (cx + s - d, cy + s),
        (cx + s, cy + s - d),
        (cx + d, cy),
        (cx + s, cy - s + d),
        (cx + s - d, cy - s),
        (cx, cy - d),
        (cx - s + d, cy - s),
        (cx - s, cy - s + d),
        (cx - d, cy),
        (cx - s, cy + s - d),
    ]]
}

fn build_glyf_loca(glyphs: &[Vec<Vec<(i16, i16)>>]) -> (Vec<u8>, Vec<u8>) {
    let mut glyf = Vec::new();
    let mut offsets: Vec<u32> = Vec::with_capacity(glyphs.len() + 1);
    for contours in glyphs {
        offsets.push(glyf.len() as u32);
        if contours.is_empty() {
            continue;
        }
        let mut x_min = i16::MAX;
        let mut y_min = i16::MAX;
        let mut x_max = i16::MIN;
        let mut y_max = i16::MIN;
        for c in contours {
            for &(x, y) in c {
                x_min = x_min.min(x);
                y_min = y_min.min(y);
                x_max = x_max.max(x);
                y_max = y_max.max(y);
            }
        }
        push_i16(&mut glyf, contours.len() as i16);
        push_i16(&mut glyf, x_min);
        push_i16(&mut glyf, y_min);
        push_i16(&mut glyf, x_max);
        push_i16(&mut glyf, y_max);

        let mut end = 0_u16;
        let mut pts = Vec::new();
        for c in contours {
            end += c.len() as u16;
            push_u16(&mut glyf, end - 1);
            pts.extend_from_slice(c);
        }
        // instructionLength = 0
        push_u16(&mut glyf, 0);
        // Flags: on-curve (0x01) for every point; 16-bit deltas (no short/same bits).
        for _ in &pts {
            glyf.push(0x01);
        }
        let mut prev_x = 0_i16;
        for &(x, _) in &pts {
            push_i16(&mut glyf, x - prev_x);
            prev_x = x;
        }
        let mut prev_y = 0_i16;
        for &(_, y) in &pts {
            push_i16(&mut glyf, y - prev_y);
            prev_y = y;
        }
        // Pad each glyph to a 4-byte boundary so loca short offsets (/2) are exact.
        while glyf.len() % 4 != 0 {
            glyf.push(0);
        }
    }
    offsets.push(glyf.len() as u32);

    // indexToLocFormat = 0: short offsets (offset / 2 as u16).
    let mut loca = Vec::with_capacity(offsets.len() * 2);
    for off in offsets {
        push_u16(&mut loca, (off / 2) as u16);
    }
    (glyf, loca)
}

fn build_head(upem: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(54);
    push_u32(&mut out, 0x0001_0000); // majorVersion=1, minorVersion=0
    push_u32(&mut out, 0x0001_0000); // fontRevision=1.0
    push_u32(&mut out, 0); // checkSumAdjustment (patched later)
    push_u32(&mut out, 0x5F0F_3CF5); // magicNumber
    push_u16(&mut out, 0x000B); // flags
    push_u16(&mut out, upem);
    out.extend_from_slice(&[0; 16]); // created + modified
    push_i16(&mut out, 0); // xMin
    push_i16(&mut out, -100); // yMin
    push_i16(&mut out, 1000); // xMax
    push_i16(&mut out, 900); // yMax
    push_u16(&mut out, 0); // macStyle
    push_u16(&mut out, 8); // lowestRecPPEM
    push_i16(&mut out, 2); // fontDirectionHint
    push_i16(&mut out, 0); // indexToLocFormat = short
    push_i16(&mut out, 0); // glyphDataFormat
    out
}

fn build_hhea(ascent: i16, descent: i16, num_metrics: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(36);
    push_u32(&mut out, 0x0001_0000); // version 1.0
    push_i16(&mut out, ascent);
    push_i16(&mut out, descent);
    push_i16(&mut out, 0); // lineGap
    push_u16(&mut out, 1000); // advanceWidthMax
    push_i16(&mut out, 0); // minLeftSideBearing
    push_i16(&mut out, 0); // minRightSideBearing
    push_i16(&mut out, 900); // xMaxExtent
    push_i16(&mut out, 1); // caretSlopeRise
    push_i16(&mut out, 0); // caretSlopeRun
    push_i16(&mut out, 0); // caretOffset
    out.extend_from_slice(&[0; 8]); // reserved
    push_i16(&mut out, 0); // metricDataFormat
    push_u16(&mut out, num_metrics);
    out
}

fn build_maxp(glyphs: &[Vec<Vec<(i16, i16)>>]) -> Vec<u8> {
    let max_pts = glyphs
        .iter()
        .map(|g| g.iter().map(Vec::len).sum::<usize>())
        .max()
        .unwrap_or(0) as u16;
    let max_contours = glyphs.iter().map(Vec::len).max().unwrap_or(0) as u16;
    let mut out = Vec::with_capacity(32);
    push_u32(&mut out, 0x0001_0000); // version 1.0 (TrueType)
    push_u16(&mut out, glyphs.len() as u16);
    push_u16(&mut out, max_pts);
    push_u16(&mut out, max_contours);
    out.extend_from_slice(&[0; 22]); // remaining maxp fields
    out
}

fn build_os2(ascent: i16, descent: i16, cmap_entries: &[(u16, u16)]) -> Vec<u8> {
    let first = cmap_entries.first().map_or(0xE711, |&(c, _)| c);
    let last = cmap_entries.last().map_or(0xE923, |&(c, _)| c);
    let mut out = vec![0_u8; 96]; // version 4
    out[0..2].copy_from_slice(&4_u16.to_be_bytes()); // version
    out[2..4].copy_from_slice(&1000_i16.to_be_bytes()); // xAvgCharWidth
    out[4..6].copy_from_slice(&400_u16.to_be_bytes()); // usWeightClass
    out[6..8].copy_from_slice(&5_u16.to_be_bytes()); // usWidthClass
    out[58..62].copy_from_slice(b"WIE "); // achVendID
    out[62..64].copy_from_slice(&0x00C0_u16.to_be_bytes()); // fsSelection: REGULAR | USE_TYPO_METRICS
    out[64..66].copy_from_slice(&first.to_be_bytes());
    out[66..68].copy_from_slice(&last.to_be_bytes());
    out[68..70].copy_from_slice(&ascent.to_be_bytes()); // sTypoAscender
    out[70..72].copy_from_slice(&descent.to_be_bytes()); // sTypoDescender
    out[72..74].copy_from_slice(&0_i16.to_be_bytes()); // sTypoLineGap
    out[74..76].copy_from_slice(&(ascent as u16).to_be_bytes()); // usWinAscent
    out[76..78].copy_from_slice(&((-descent) as u16).to_be_bytes()); // usWinDescent
    out[78..82].copy_from_slice(&1_u32.to_be_bytes()); // ulCodePageRange1
    out[86..88].copy_from_slice(&500_i16.to_be_bytes()); // sxHeight
    out[88..90].copy_from_slice(&800_i16.to_be_bytes()); // sCapHeight
    out
}

fn build_hmtx(advance: u16, count: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(count * 4);
    for _ in 0..count {
        push_u16(&mut out, advance);
        push_i16(&mut out, 0);
    }
    out
}

fn build_cmap(entries: &[(u16, u16)]) -> Vec<u8> {
    // One format-4 subtable shared by Windows Unicode BMP (3, 1).
    let seg_count = (entries.len() + 1) as u16;
    let seg_count_x2 = seg_count * 2;
    let entry_selector = (seg_count as f32).log2().floor() as u16;
    let search_range = 2 * (1_u16 << entry_selector);
    let range_shift = seg_count_x2 - search_range;

    let mut sub = Vec::new();
    push_u16(&mut sub, 4); // format
    push_u16(&mut sub, 0); // length (patched)
    push_u16(&mut sub, 0); // language
    push_u16(&mut sub, seg_count_x2);
    push_u16(&mut sub, search_range);
    push_u16(&mut sub, entry_selector);
    push_u16(&mut sub, range_shift);
    for &(cp, _) in entries {
        push_u16(&mut sub, cp);
    }
    push_u16(&mut sub, 0xFFFF); // endCode sentinel
    push_u16(&mut sub, 0); // reservedPad
    for &(cp, _) in entries {
        push_u16(&mut sub, cp);
    }
    push_u16(&mut sub, 0xFFFF); // startCode sentinel
    for &(cp, gid) in entries {
        push_i16(&mut sub, gid.wrapping_sub(cp) as i16);
    }
    push_i16(&mut sub, 1); // idDelta sentinel
    for _ in 0..seg_count {
        push_u16(&mut sub, 0); // idRangeOffset
    }
    let sub_len = sub.len() as u16;
    sub[2..4].copy_from_slice(&sub_len.to_be_bytes());

    let mut out = Vec::new();
    push_u16(&mut out, 0); // version
    push_u16(&mut out, 1); // numTables
    push_u16(&mut out, 3); // platformID = Windows
    push_u16(&mut out, 1); // encodingID = Unicode BMP
    push_u32(&mut out, 12); // offset
    out.extend_from_slice(&sub);
    out
}

fn build_name(family: &str) -> Vec<u8> {
    let ps_name: String = family.chars().filter(|c| !c.is_whitespace()).collect();
    let records: &[(u16, &str)] = &[
        (1, family),    // Font Family
        (2, "Regular"), // Subfamily
        (4, family),    // Full name
        (6, &ps_name),  // PostScript name
    ];
    let mut strings = Vec::new();
    let mut entries = Vec::new();
    for &(name_id, text) in records {
        let offset = strings.len() as u16;
        for u in text.encode_utf16() {
            push_u16(&mut strings, u);
        }
        let len = strings.len() as u16 - offset;
        entries.push((name_id, len, offset));
    }
    let storage_offset = (6 + entries.len() * 12) as u16;
    let mut out = Vec::new();
    push_u16(&mut out, 0); // format
    push_u16(&mut out, entries.len() as u16);
    push_u16(&mut out, storage_offset);
    for (name_id, len, offset) in entries {
        push_u16(&mut out, 3); // Windows
        push_u16(&mut out, 1); // Unicode BMP
        push_u16(&mut out, 0x0409); // en-US
        push_u16(&mut out, name_id);
        push_u16(&mut out, len);
        push_u16(&mut out, offset);
    }
    out.extend_from_slice(&strings);
    out
}

fn build_post() -> Vec<u8> {
    let mut out = vec![0_u8; 32];
    out[0..4].copy_from_slice(&0x0003_0000_u32.to_be_bytes()); // version 3.0 (no glyph names)
    out
}

fn assemble_sfnt(tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let num_tables = tables.len() as u16;
    let entry_selector = (num_tables as f32).log2().floor() as u16;
    let search_range = (1_u16 << entry_selector) * 16;
    let range_shift = num_tables * 16 - search_range;

    let mut out = Vec::new();
    push_u32(&mut out, 0x0001_0000); // sfntVersion = TrueType
    push_u16(&mut out, num_tables);
    push_u16(&mut out, search_range);
    push_u16(&mut out, entry_selector);
    push_u16(&mut out, range_shift);

    let mut offset = 12 + tables.len() * 16;
    let mut head_offset = 0;
    for (tag, data) in tables {
        if tag == b"head" {
            head_offset = offset;
        }
        out.extend_from_slice(tag);
        push_u32(&mut out, sfnt_checksum(data));
        push_u32(&mut out, offset as u32);
        push_u32(&mut out, data.len() as u32);
        offset += (data.len() + 3) & !3;
    }
    for (_, data) in tables {
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    let adjustment = 0xB1B0_AFBA_u32.wrapping_sub(sfnt_checksum(&out));
    out[head_offset + 8..head_offset + 12].copy_from_slice(&adjustment.to_be_bytes());
    out
}

fn sfnt_checksum(bytes: &[u8]) -> u32 {
    let mut sum = 0_u32;
    for chunk in bytes.chunks(4) {
        let mut word = [0_u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum = sum.wrapping_add(u32::from_be_bytes(word));
    }
    sum
}

fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn push_i16(out: &mut Vec<u8>, v: i16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use ab_glyph::{Font, FontRef, Glyph, PxScale, ScaleFont};

    use super::build_ttf;

    #[test]
    fn segoe_icons_ttf_parses_and_rasterizes_caption_buttons() {
        let bytes = build_ttf("Segoe Fluent Icons");
        let font = FontRef::try_from_slice(&bytes).expect("valid TrueType font");
        let scaled = font.as_scaled(PxScale::from(16.0));
        for ch in ['\u{E8BB}', '\u{E921}', '\u{E922}', '\u{E923}'] {
            let gid = font.glyph_id(ch);
            assert_ne!(
                gid.0, 0,
                "U+{:04X} must map to a non-notdef glyph",
                ch as u32
            );
            let outlined = scaled
                .outline_glyph(Glyph {
                    id: gid,
                    scale: scaled.scale(),
                    position: ab_glyph::point(0.0, 14.0),
                })
                .expect("caption glyph must have an outline");
            let mut lit = 0usize;
            outlined.draw(|_, _, cov| {
                if cov > 0.1 {
                    lit += 1;
                }
            });
            assert!(lit > 4, "U+{:04X} must paint pixels, got {lit}", ch as u32);
        }
    }
}
