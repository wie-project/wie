//! The D3D12 interface identities: every `IID` this module answers.
//!
//! Kept in its own file because a `QueryInterface` is only as good as these
//! sixteen-byte literals: one transposed byte turns a `QueryInterface` into a
//! silent `E_NOINTERFACE`, and nothing in the rest of the module reads them as
//! values. [`guid`] writes a `GUID` field by field from the four numbers the
//! header declares, so each literal can be checked against the comment beside it.

// ── Interface identities ───────────────────────────────────────────────────

/// A `GUID` in the byte order a `REFIID` points at: `Data1` little-endian,
/// `Data2`/`Data3` little-endian, `Data4` verbatim.
///
/// Written as the four fields the header declares rather than as sixteen hex
/// bytes, so the literal can be checked line-for-line against the comment beside
/// it — a transposed GUID is a `QueryInterface` that silently answers
/// `E_NOINTERFACE`.
pub(crate) const fn guid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> [u8; 16] {
    let d1 = data1.to_le_bytes();
    let d2 = data2.to_le_bytes();
    let d3 = data3.to_le_bytes();
    [
        d1[0], d1[1], d1[2], d1[3], d2[0], d2[1], d3[0], d3[1], data4[0], data4[1], data4[2],
        data4[3], data4[4], data4[5], data4[6], data4[7],
    ]
}

/// `IID_ID3D12Object` = `{C4FEC28F-7966-4E95-9F94-F431CB56C3B8}`.
pub(crate) const IID_ID3D12_OBJECT: [u8; 16] = guid(
    0xC4FE_C28F,
    0x7966,
    0x4E95,
    [0x9F, 0x94, 0xF4, 0x31, 0xCB, 0x56, 0xC3, 0xB8],
);
/// `IID_ID3D12DeviceChild` = `{905DB94B-A00C-4140-9DF5-2B64CA9EA357}`.
pub(crate) const IID_ID3D12_DEVICE_CHILD: [u8; 16] = guid(
    0x905D_B94B,
    0xA00C,
    0x4140,
    [0x9D, 0xF5, 0x2B, 0x64, 0xCA, 0x9E, 0xA3, 0x57],
);
/// `IID_ID3D12Pageable` = `{63EE58FB-1268-4835-86DA-F008CE62F0D6}`.
pub(crate) const IID_ID3D12_PAGEABLE: [u8; 16] = guid(
    0x63EE_58FB,
    0x1268,
    0x4835,
    [0x86, 0xDA, 0xF0, 0x08, 0xCE, 0x62, 0xF0, 0xD6],
);

/// `ID3D12Device` … `ID3D12Device4`, the version ladder a device answers.
pub(crate) const DEVICE_IIDS: &[[u8; 16]] = &[
    IID_ID3D12_OBJECT,
    // {189819F1-1DB6-4B57-BE54-1821339B85F7}
    guid(
        0x1898_19F1,
        0x1DB6,
        0x4B57,
        [0xBE, 0x54, 0x18, 0x21, 0x33, 0x9B, 0x85, 0xF7],
    ),
    // {77ACCE80-638E-4E65-8895-C1F23386863E}
    guid(
        0x77AC_CE80,
        0x638E,
        0x4E65,
        [0x88, 0x95, 0xC1, 0xF2, 0x33, 0x86, 0x86, 0x3E],
    ),
    // {30BAA41E-B15B-475C-A0BB-1AF5C5B64328}
    guid(
        0x30BA_A41E,
        0xB15B,
        0x475C,
        [0xA0, 0xBB, 0x1A, 0xF5, 0xC5, 0xB6, 0x43, 0x28],
    ),
    // {81DADC15-2BAD-443C-9594-93CFEF2BFD0D}
    guid(
        0x81DA_DC15,
        0x2BAD,
        0x443C,
        [0x95, 0x94, 0x93, 0xCF, 0xEF, 0x2B, 0xFD, 0x0D],
    ),
    // {E865DF17-A9EE-46F9-A463-3098315AA2E5}
    guid(
        0xE865_DF17,
        0xA9EE,
        0x46F9,
        [0xA4, 0x63, 0x30, 0x98, 0x31, 0x5A, 0xA2, 0xE5],
    ),
];

/// `ID3D12CommandQueue`: `IUnknown` + `ID3D12Object` + `ID3D12Pageable` + itself.
pub(crate) const QUEUE_IIDS: &[[u8; 16]] = &[
    IID_ID3D12_OBJECT,
    IID_ID3D12_PAGEABLE,
    // {0EC5DB70-532F-49A1-9460-2FA1D8C87D0F}
    guid(
        0x0EC5_DB70,
        0x532F,
        0x49A1,
        [0x94, 0x60, 0x2F, 0xA1, 0xD8, 0xC8, 0x7D, 0x0F],
    ),
];

/// `ID3D12CommandAllocator`.
pub(crate) const ALLOCATOR_IIDS: &[[u8; 16]] = &[
    IID_ID3D12_OBJECT,
    IID_ID3D12_PAGEABLE,
    // {6102DEE4-AF59-4B09-B999-B44D73F09B24}
    guid(
        0x6102_DEE4,
        0xAF59,
        0x4B09,
        [0xB9, 0x99, 0xB4, 0x4D, 0x73, 0xF0, 0x9B, 0x24],
    ),
];

/// `ID3D12GraphicsCommandList`, plus the `ID3D12CommandList` it derives from.
pub(crate) const COMMAND_LIST_IIDS: &[[u8; 16]] = &[
    IID_ID3D12_OBJECT,
    IID_ID3D12_DEVICE_CHILD,
    // {7116D91C-E7E4-471E-B8DE-7118D6DCD51A} — ID3D12CommandList
    guid(
        0x7116_D91C,
        0xE7E4,
        0x471E,
        [0xB8, 0xDE, 0x71, 0x18, 0xD6, 0xDC, 0xD5, 0x1A],
    ),
    // {5B160D0F-AC1B-4185-8BA8-B3AE42A5A455} — ID3D12GraphicsCommandList
    guid(
        0x5B16_0D0F,
        0xAC1B,
        0x4185,
        [0x8B, 0xA8, 0xB3, 0xAE, 0x42, 0xA5, 0xA4, 0x55],
    ),
];

/// `ID3D12DescriptorHeap`.
pub(crate) const DESCRIPTOR_HEAP_IIDS: &[[u8; 16]] = &[
    IID_ID3D12_OBJECT,
    IID_ID3D12_DEVICE_CHILD,
    IID_ID3D12_PAGEABLE,
    // {8EFB471D-616C-4F49-90F7-127BB763FA51}
    guid(
        0x8EFB_471D,
        0x616C,
        0x4F49,
        [0x90, 0xF7, 0x12, 0x7B, 0xB7, 0x63, 0xFA, 0x51],
    ),
];

/// `ID3D12Heap`.
pub(crate) const HEAP_IIDS: &[[u8; 16]] = &[
    IID_ID3D12_OBJECT,
    IID_ID3D12_DEVICE_CHILD,
    IID_ID3D12_PAGEABLE,
    // {6B3B2502-6E51-45B3-90EE-9884265E8DF3}
    guid(
        0x6B3B_2502,
        0x6E51,
        0x45B3,
        [0x90, 0xEE, 0x98, 0x84, 0x26, 0x5E, 0x8D, 0xF3],
    ),
];

/// `ID3D12Resource`.
pub(crate) const RESOURCE_IIDS: &[[u8; 16]] = &[
    IID_ID3D12_OBJECT,
    IID_ID3D12_DEVICE_CHILD,
    IID_ID3D12_PAGEABLE,
    // {696442BE-A72E-4059-BC79-5B5C98040FAD}
    guid(
        0x6964_42BE,
        0xA72E,
        0x4059,
        [0xBC, 0x79, 0x5B, 0x5C, 0x98, 0x04, 0x0F, 0xAD],
    ),
];

/// `ID3D12PipelineState`.
pub(crate) const PIPELINE_STATE_IIDS: &[[u8; 16]] = &[
    IID_ID3D12_OBJECT,
    IID_ID3D12_DEVICE_CHILD,
    IID_ID3D12_PAGEABLE,
    // {765A30F3-F624-4C6F-A828-ACE948622445}
    guid(
        0x765A_30F3,
        0xF624,
        0x4C6F,
        [0xA8, 0x28, 0xAC, 0xE9, 0x48, 0x62, 0x24, 0x45],
    ),
];

/// `ID3D12RootSignature`.
pub(crate) const ROOT_SIGNATURE_IIDS: &[[u8; 16]] = &[
    IID_ID3D12_OBJECT,
    IID_ID3D12_DEVICE_CHILD,
    // {C54A6B66-72DF-4EE8-8BE5-A946A1429214}
    guid(
        0xC54A_6B66,
        0x72DF,
        0x4EE8,
        [0x8B, 0xE5, 0xA9, 0x46, 0xA1, 0x42, 0x92, 0x14],
    ),
];

/// `ID3D12CommandSignature`.
pub(crate) const COMMAND_SIGNATURE_IIDS: &[[u8; 16]] = &[
    IID_ID3D12_OBJECT,
    IID_ID3D12_DEVICE_CHILD,
    IID_ID3D12_PAGEABLE,
    // {C36A797C-EC80-4F0A-8985-A7B4622514D6}
    guid(
        0xC36A_797C,
        0xEC80,
        0x4F0A,
        [0x89, 0x85, 0xA7, 0xB4, 0x62, 0x25, 0x14, 0xD6],
    ),
];

/// `ID3D12QueryHeap`.
pub(crate) const QUERY_HEAP_IIDS: &[[u8; 16]] = &[
    IID_ID3D12_OBJECT,
    IID_ID3D12_DEVICE_CHILD,
    IID_ID3D12_PAGEABLE,
    // {0D9658AE-ED45-469E-A61D-970EC583CAB4}
    guid(
        0x0D96_58AE,
        0xED45,
        0x469E,
        [0xA6, 0x1D, 0x97, 0x0E, 0xC5, 0x83, 0xCA, 0xB4],
    ),
];

/// `ID3D12Fence` … `ID3D12Fence1`.
pub(crate) const FENCE_IIDS: &[[u8; 16]] = &[
    IID_ID3D12_OBJECT,
    IID_ID3D12_DEVICE_CHILD,
    IID_ID3D12_PAGEABLE,
    // {0A753DCF-C4D8-4B91-ADF6-BE5A60D95A76}
    guid(
        0x0A75_3DCF,
        0xC4D8,
        0x4B91,
        [0xAD, 0xF6, 0xBE, 0x5A, 0x60, 0xD9, 0x5A, 0x76],
    ),
    // {433685FE-E22B-4CA0-A8DB-B5B5E0C4DD0A} — ID3D12Fence1
    guid(
        0x4336_85FE,
        0xE22B,
        0x4CA0,
        [0xA8, 0xDB, 0xB5, 0xB5, 0xE0, 0xC4, 0xDD, 0x0A],
    ),
];

/// `ID3D12RootSignatureDeserializer` =
/// `{34AB647B-3CC8-46AC-841B-C0965645C046}`.
pub(crate) const DESERIALIZER_IIDS: &[[u8; 16]] = &[guid(
    0x34AB_647B,
    0x3CC8,
    0x46AC,
    [0x84, 0x1B, 0xC0, 0x96, 0x56, 0x45, 0xC0, 0x46],
)];

/// `ID3D12VersionedRootSignatureDeserializer` =
/// `{7F91CE67-090C-4BB7-B78E-ED8FF0A2DA1F}`.
pub(crate) const VERSIONED_DESERIALIZER_IIDS: &[[u8; 16]] = &[guid(
    0x7F91_CE67,
    0x090C,
    0x4BB7,
    [0xB7, 0x8E, 0xED, 0x8F, 0xF0, 0xA2, 0xDA, 0x1F],
)];

/// `ID3D12Debug` … `ID3D12Debug1`.
pub(crate) const DEBUG_IIDS: &[[u8; 16]] = &[
    // {344488B7-6846-474B-B989-F027448245E0}
    guid(
        0x3444_88B7,
        0x6846,
        0x474B,
        [0xB9, 0x89, 0xF0, 0x27, 0x44, 0x82, 0x45, 0xE0],
    ),
    // {AFFAA4CA-63FE-4D8E-B8AD-159000AF4304} — ID3D12Debug1
    guid(
        0xAFFA_A4CA,
        0x63FE,
        0x4D8E,
        [0xB8, 0xAD, 0x15, 0x90, 0x00, 0xAF, 0x43, 0x04],
    ),
];

/// `ID3D12PipelineLibrary` = `{C64226A8-9201-46AF-B4CC-53FB9FF7414F}`.
pub(crate) const PIPELINE_LIBRARY_IIDS: &[[u8; 16]] = &[
    IID_ID3D12_OBJECT,
    IID_ID3D12_DEVICE_CHILD,
    guid(
        0xC642_26A8,
        0x9201,
        0x46AF,
        [0xB4, 0xCC, 0x53, 0xFB, 0x9F, 0xF7, 0x41, 0x4F],
    ),
];

/// `ID3D12DeviceFactory` = `{61F307D3-D34E-4E7C-8371-8E23A7F1A0D8}`.
pub(crate) const DEVICE_FACTORY_IIDS: &[[u8; 16]] = &[guid(
    0x61F3_07D3,
    0xD34E,
    0x4E7C,
    [0x83, 0x71, 0x8E, 0x23, 0xA7, 0xF1, 0xA0, 0xD8],
)];
