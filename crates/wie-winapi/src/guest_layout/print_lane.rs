//! The print lane's `DOCINFOW` — the one print-pipeline struct a guest still
//! hands WIE directly, through `StartDocW`.
//!
//! The dialog structs that used to live beside it (`CHOOSEFONTW`, `PRINTDLGW`,
//! `DEVMODEW`, `DEVNAMES`, `PAGESETUPDLGW`) went with the builtin common
//! dialogs: Wine's `comdlg32.dll` now owns those buffers inside the guest.

use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

/// Win64 `DOCINFOW` (wingdi.h): `int cbSize` @0, [pad @4], `LPCWSTR
/// lpszDocName` @8, `LPCWSTR lpszOutput` @16, `LPCWSTR lpszDatatype` @24,
/// `DWORD fwType` @32, [trailing pad @36] — 40 bytes, align 8.
///
/// The explicit `_pad`/`_pad_tail` fields exist because zerocopy 0.8's
/// `IntoBytes` derive rejects implicit padding (interior AND trailing); the
/// zero-fill write path keeps them zeroed like the old per-field handler did.
#[derive(Debug, Clone, Copy, KnownLayout, Immutable, FromBytes, IntoBytes)]
#[repr(C)]
pub(crate) struct DocInfoW {
    pub(crate) cb_size: i32,
    /// Win64 alignment padding between `cbSize` and the first pointer.
    pub(crate) _pad: [u8; 4],
    pub(crate) lpsz_doc_name: u64,
    pub(crate) lpsz_output: u64,
    pub(crate) lpsz_datatype: u64,
    pub(crate) fw_type: u32,
    /// Trailing padding to the struct's 8-byte alignment.
    pub(crate) _pad_tail: [u8; 4],
}

/// Compile-time layout check for [`DocInfoW`].
const _: () = {
    assert!(
        core::mem::size_of::<DocInfoW>() == 40,
        "DOCINFOW must be 40 bytes on Win64"
    );
    assert!(core::mem::offset_of!(DocInfoW, cb_size) == 0, "cbSize @0");
    assert!(core::mem::offset_of!(DocInfoW, _pad) == 4, "DOCINFO pad @4");
    assert!(
        core::mem::offset_of!(DocInfoW, lpsz_doc_name) == 8,
        "lpszDocName @8"
    );
    assert!(
        core::mem::offset_of!(DocInfoW, lpsz_output) == 16,
        "lpszOutput @16"
    );
    assert!(
        core::mem::offset_of!(DocInfoW, lpsz_datatype) == 24,
        "lpszDatatype @24"
    );
    assert!(core::mem::offset_of!(DocInfoW, fw_type) == 32, "fwType @32");
    assert!(
        core::mem::offset_of!(DocInfoW, _pad_tail) == 36,
        "DOCINFO trailing pad @36"
    );
};

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::guest_memory::{with_typed_read, with_typed_write};
    use wie_cpu::{CpuEngine, IcedCpu, RwxPerms};

    /// Minimal engine with mapped guest memory for view round-trips.
    fn test_engine() -> IcedCpu {
        let mut cpu = IcedCpu::open_x86_64();
        cpu.mem_map(0x1000, 0x10_0000, RwxPerms::ALL)
            .expect("map test memory");
        cpu
    }

    /// Read the raw guest bytes at `va` (bypasses the typed views).
    fn raw_bytes(engine: &mut IcedCpu, va: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; len];
        engine.mem_read(va, &mut bytes).expect("read raw bytes");
        bytes
    }

    #[test]
    fn doc_info_w_round_trip_pins_padding_and_pointer_offsets() {
        let mut engine = test_engine();
        let va = 0x7100_u64;
        with_typed_write::<DocInfoW, _, _>(&mut engine, va, |docinfo| {
            docinfo.cb_size = 40;
            docinfo.lpsz_doc_name = 0x1111_2222_3333_4444;
            docinfo.lpsz_output = 0x5555_6666_7777_8888;
            docinfo.lpsz_datatype = 0xAAAA_BBBB_CCCC_DDDD;
            docinfo.fw_type = 0x00AB_CDEF;
            Ok(())
        })
        .expect("typed DOCINFOW write");
        let bytes = raw_bytes(&mut engine, va, 40);
        assert_eq!(&bytes[0..4], &40_i32.to_le_bytes());
        assert_eq!(&bytes[4..8], &[0; 4], "cbSize→pointer alignment pad");
        assert_eq!(&bytes[8..16], &0x1111_2222_3333_4444_u64.to_le_bytes());
        assert_eq!(&bytes[16..24], &0x5555_6666_7777_8888_u64.to_le_bytes());
        assert_eq!(&bytes[24..32], &0xAAAA_BBBB_CCCC_DDDD_u64.to_le_bytes());
        assert_eq!(&bytes[32..36], &0x00AB_CDEF_u32.to_le_bytes());
        assert_eq!(&bytes[36..40], &[0; 4], "DOCINFOW trailing pad");

        with_typed_read::<DocInfoW, _, _>(&mut engine, va, |docinfo| {
            assert_eq!(docinfo.cb_size, 40);
            assert_eq!(docinfo.lpsz_doc_name, 0x1111_2222_3333_4444);
            assert_eq!(docinfo.lpsz_output, 0x5555_6666_7777_8888);
            assert_eq!(docinfo.lpsz_datatype, 0xAAAA_BBBB_CCCC_DDDD);
            assert_eq!(docinfo.fw_type, 0x00AB_CDEF);
            Ok(())
        })
        .expect("typed DOCINFOW read");
    }
}
