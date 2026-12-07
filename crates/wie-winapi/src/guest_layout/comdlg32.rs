//! comdlg32 lane: `OpenFileName` — the common-dialog struct the host file
//! panel reads and writes back.

use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

/// Win64 `OPENFILENAMEW` (commdlg.h): `DWORD lStructSize` @0, [pad @4], `HWND
/// hwndOwner` @8, `HINSTANCE hInstance` @16, `LPCWSTR lpstrFilter` @24, `LPWSTR
/// lpstrCustomFilter` @32, `DWORD nMaxCustFilter` @40, `nFilterIndex` @44,
/// `LPWSTR lpstrFile` @48, `DWORD nMaxFile` @56, [pad @60], `LPWSTR
/// lpstrFileTitle` @64, `DWORD nMaxFileTitle` @72, [pad @76], `LPCWSTR
/// lpstrInitialDir` @80, `lpstrTitle` @88, `DWORD Flags` @96, `WORD
/// nFileOffset` @100, `nFileExtension` @102, `LPCWSTR lpstrDefExt` @104,
/// `LPARAM lCustData` @112, `LPOFNHOOKPROC lpfnHook` @120, `LPCWSTR
/// lpTemplateName` @128, `void* pvReserved` @136, `DWORD dwReserved` @144,
/// `FlagsEx` @148 — 152 bytes, align 8.
///
/// Sizes and offsets verified against mingw-w64 14.0.0 `commdlg.h`, whose
/// `OPENFILENAMEW` carries the Vista+ reserved tail (`pvReserved` /
/// `dwReserved` / `FlagsEx`). The A-variant (`OPENFILENAMEA`) has the
/// identical layout — the strings are ANSI but every offset matches — so the
/// host reads both through this one type. The `_pad` fields follow the
/// `IntoBytes` explicit-padding rule; the read-modify-write path restores the
/// guest's original pad bytes.
#[derive(Debug, Clone, Copy, KnownLayout, Immutable, FromBytes, IntoBytes)]
#[repr(C)]
pub(crate) struct OpenFileName {
    pub(crate) l_struct_size: u32,
    /// Win64 alignment padding before `hwndOwner`.
    pub(crate) _pad: [u8; 4],
    pub(crate) hwnd_owner: u64,
    pub(crate) h_instance: u64,
    pub(crate) lpstr_filter: u64,
    pub(crate) lpstr_custom_filter: u64,
    pub(crate) n_max_cust_filter: u32,
    pub(crate) n_filter_index: u32,
    pub(crate) lpstr_file: u64,
    pub(crate) n_max_file: u32,
    /// Win64 alignment padding before `lpstrFileTitle`.
    pub(crate) _pad2: [u8; 4],
    pub(crate) lpstr_file_title: u64,
    pub(crate) n_max_file_title: u32,
    /// Win64 alignment padding before `lpstrInitialDir`.
    pub(crate) _pad3: [u8; 4],
    pub(crate) lpstr_initial_dir: u64,
    pub(crate) lpstr_title: u64,
    pub(crate) flags: u32,
    pub(crate) n_file_offset: u16,
    pub(crate) n_file_extension: u16,
    pub(crate) lpstr_def_ext: u64,
    pub(crate) l_cust_data: u64,
    pub(crate) lpfn_hook: u64,
    pub(crate) lp_template_name: u64,
    /// Vista+ reserved tail (mingw-w64 commdlg.h) — read/written whole so the
    /// guest's `pvReserved`/`dwReserved`/`FlagsEx` survive the write-back.
    pub(crate) pv_reserved: u64,
    pub(crate) dw_reserved: u32,
    pub(crate) flags_ex: u32,
}

/// Compile-time layout check for [`OpenFileName`].
const _: () = {
    assert!(
        core::mem::size_of::<OpenFileName>() == 152,
        "OPENFILENAMEW must be 152 bytes on Win64 (mingw-w64 14.0.0)"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, l_struct_size) == 0,
        "lStructSize @0"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, _pad) == 4,
        "OPENFILENAME pad @4"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, hwnd_owner) == 8,
        "hwndOwner @8"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, h_instance) == 16,
        "hInstance @16"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, lpstr_filter) == 24,
        "lpstrFilter @24"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, lpstr_custom_filter) == 32,
        "lpstrCustomFilter @32"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, n_max_cust_filter) == 40,
        "nMaxCustFilter @40"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, n_filter_index) == 44,
        "nFilterIndex @44"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, lpstr_file) == 48,
        "lpstrFile @48"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, n_max_file) == 56,
        "nMaxFile @56"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, _pad2) == 60,
        "OPENFILENAME pad @60"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, lpstr_file_title) == 64,
        "lpstrFileTitle @64"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, n_max_file_title) == 72,
        "nMaxFileTitle @72"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, _pad3) == 76,
        "OPENFILENAME pad @76"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, lpstr_initial_dir) == 80,
        "lpstrInitialDir @80"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, lpstr_title) == 88,
        "lpstrTitle @88"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, flags) == 96,
        "Flags @96"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, n_file_offset) == 100,
        "nFileOffset @100"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, n_file_extension) == 102,
        "nFileExtension @102"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, lpstr_def_ext) == 104,
        "lpstrDefExt @104"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, l_cust_data) == 112,
        "lCustData @112"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, lpfn_hook) == 120,
        "lpfnHook @120"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, lp_template_name) == 128,
        "lpTemplateName @128"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, pv_reserved) == 136,
        "pvReserved @136"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, dw_reserved) == 144,
        "dwReserved @144"
    );
    assert!(
        core::mem::offset_of!(OpenFileName, flags_ex) == 148,
        "FlagsEx @148"
    );
};

#[cfg(test)]
mod tests {
    use super::*;

    use wie_cpu::CpuEngine;

    use crate::guest_memory::{read_typed_copy, with_typed_read, write_typed_copy};
    use crate::test_support::test_engine;

    /// Read `len` raw bytes back out of guest memory.
    fn raw_bytes(engine: &mut wie_cpu::IcedCpu, address: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; len];
        engine.mem_read(address, &mut bytes).expect("raw read");
        bytes
    }

    /// Every field lands at the offset the mingw-w64 header pins — the
    /// round-trip a guest's `OPENFILENAME` depends on.
    #[test]
    fn open_file_name_reads_every_field_from_its_documented_offset() {
        let mut engine = test_engine();
        let va = 0xA100_u64;
        let mut bytes = vec![0_u8; 152];
        bytes[0..4].copy_from_slice(&152_u32.to_le_bytes()); // lStructSize
        bytes[8..16].copy_from_slice(&0x0102_0304_0506_0708_u64.to_le_bytes()); // hwndOwner
        bytes[16..24].copy_from_slice(&0x1112_1314_1516_1718_u64.to_le_bytes()); // hInstance
        bytes[24..32].copy_from_slice(&0x2122_2324_2526_2728_u64.to_le_bytes()); // lpstrFilter
        bytes[32..40].copy_from_slice(&0x3132_3334_3536_3738_u64.to_le_bytes()); // lpstrCustomFilter
        bytes[40..44].copy_from_slice(&260_u32.to_le_bytes()); // nMaxCustFilter
        bytes[44..48].copy_from_slice(&2_u32.to_le_bytes()); // nFilterIndex
        bytes[48..56].copy_from_slice(&0x4142_4344_4546_4748_u64.to_le_bytes()); // lpstrFile
        bytes[56..60].copy_from_slice(&260_u32.to_le_bytes()); // nMaxFile
        bytes[64..72].copy_from_slice(&0x5152_5354_5556_5758_u64.to_le_bytes()); // lpstrFileTitle
        bytes[72..76].copy_from_slice(&80_u32.to_le_bytes()); // nMaxFileTitle
        bytes[80..88].copy_from_slice(&0x6162_6364_6566_6768_u64.to_le_bytes()); // lpstrInitialDir
        bytes[88..96].copy_from_slice(&0x7172_7374_7576_7778_u64.to_le_bytes()); // lpstrTitle
        bytes[96..100].copy_from_slice(&0x0008_u32.to_le_bytes()); // Flags
        bytes[100..102].copy_from_slice(&9_u16.to_le_bytes()); // nFileOffset
        bytes[102..104].copy_from_slice(&15_u16.to_le_bytes()); // nFileExtension
        bytes[104..112].copy_from_slice(&0x8182_8384_8586_8788_u64.to_le_bytes()); // lpstrDefExt
        bytes[112..120].copy_from_slice(&0x9192_9394_9596_9798_u64.to_le_bytes()); // lCustData
        bytes[120..128].copy_from_slice(&0xA1A2_A3A4_A5A6_A7A8_u64.to_le_bytes()); // lpfnHook
        bytes[128..136].copy_from_slice(&0xB1B2_B3B4_B5B6_B7B8_u64.to_le_bytes()); // lpTemplateName
        bytes[136..144].copy_from_slice(&0xC1C2_C3C4_C5C6_C7C8_u64.to_le_bytes()); // pvReserved
        bytes[144..148].copy_from_slice(&0xD1D2_D3D4_u32.to_le_bytes()); // dwReserved
        bytes[148..152].copy_from_slice(&0xE1E2_E3E4_u32.to_le_bytes()); // FlagsEx
        engine
            .mem_write(va, &bytes)
            .expect("write raw OPENFILENAME");

        with_typed_read::<OpenFileName, _, _>(&mut engine, va, |ofn| {
            assert_eq!(ofn.l_struct_size, 152);
            assert_eq!(ofn.hwnd_owner, 0x0102_0304_0506_0708);
            assert_eq!(ofn.h_instance, 0x1112_1314_1516_1718);
            assert_eq!(ofn.lpstr_filter, 0x2122_2324_2526_2728);
            assert_eq!(ofn.lpstr_custom_filter, 0x3132_3334_3536_3738);
            assert_eq!(ofn.n_max_cust_filter, 260);
            assert_eq!(ofn.n_filter_index, 2);
            assert_eq!(ofn.lpstr_file, 0x4142_4344_4546_4748);
            assert_eq!(ofn.n_max_file, 260);
            assert_eq!(ofn.lpstr_file_title, 0x5152_5354_5556_5758);
            assert_eq!(ofn.n_max_file_title, 80);
            assert_eq!(ofn.lpstr_initial_dir, 0x6162_6364_6566_6768);
            assert_eq!(ofn.lpstr_title, 0x7172_7374_7576_7778);
            assert_eq!(ofn.flags, 0x0008);
            assert_eq!(ofn.n_file_offset, 9);
            assert_eq!(ofn.n_file_extension, 15);
            assert_eq!(ofn.lpstr_def_ext, 0x8182_8384_8586_8788);
            assert_eq!(ofn.l_cust_data, 0x9192_9394_9596_9798);
            assert_eq!(ofn.lpfn_hook, 0xA1A2_A3A4_A5A6_A7A8);
            assert_eq!(ofn.lp_template_name, 0xB1B2_B3B4_B5B6_B7B8);
            assert_eq!(ofn.pv_reserved, 0xC1C2_C3C4_C5C6_C7C8);
            assert_eq!(ofn.dw_reserved, 0xD1D2_D3D4);
            assert_eq!(ofn.flags_ex, 0xE1E2_E3E4);
            Ok(())
        })
        .expect("typed OPENFILENAME read");
    }

    /// The `write_selected_path` pattern: snapshot → edit → whole-struct
    /// write-back must leave every other field (and pad) byte-identical —
    /// the OPENFILENAME write-back must not clobber the guest's untouched
    /// fields or the reserved tail.
    #[test]
    fn open_file_name_read_modify_write_preserves_untouched_fields() {
        let mut engine = test_engine();
        let va = 0xA300_u64;
        let mut bytes = vec![0_u8; 152];
        bytes[0..4].copy_from_slice(&152_u32.to_le_bytes());
        bytes[8..16].copy_from_slice(&0x00AA_0001_u64.to_le_bytes()); // hwndOwner
        bytes[48..56].copy_from_slice(&0x6000_u64.to_le_bytes()); // lpstrFile
        bytes[56..60].copy_from_slice(&260_u32.to_le_bytes()); // nMaxFile
        bytes[60..64].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]); // pad (nonzero)
        bytes[96..100].copy_from_slice(&0x0000_0008_u32.to_le_bytes()); // Flags
        bytes[136..144].copy_from_slice(&0xDEAD_BEEF_CAFE_F00D_u64.to_le_bytes());
        engine
            .mem_write(va, &bytes)
            .expect("write raw OPENFILENAME");

        let mut ofn = read_typed_copy::<OpenFileName>(&mut engine, va).expect("typed read");
        ofn.n_file_offset = 9;
        ofn.n_file_extension = 15;
        write_typed_copy(&mut engine, va, ofn).expect("typed write-back");
        let after = raw_bytes(&mut engine, va, 152);
        assert_eq!(&after[0..4], &152_u32.to_le_bytes());
        assert_eq!(&after[8..16], &0x00AA_0001_u64.to_le_bytes());
        assert_eq!(&after[60..64], &[0xAA, 0xBB, 0xCC, 0xDD], "pad preserved");
        assert_eq!(
            &after[96..100],
            &0x0000_0008_u32.to_le_bytes(),
            "Flags preserved"
        );
        assert_eq!(&after[100..102], &9_u16.to_le_bytes(), "nFileOffset");
        assert_eq!(&after[102..104], &15_u16.to_le_bytes(), "nFileExtension");
        assert_eq!(
            &after[136..144],
            &0xDEAD_BEEF_CAFE_F00D_u64.to_le_bytes(),
            "pvReserved preserved"
        );
    }
}
