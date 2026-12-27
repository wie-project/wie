//! Files dropped from the Mac: `WM_DROPFILES`.
//!
//! The host has no guest memory to write to, so it stores the paths here and
//! posts the message with a stand-in for the `HDROP`. When the guest takes the
//! message out of its queue the stand-in becomes a real one: a `DROPFILES` block
//! on the guest heap, which Wine's `shell32.dll` reads for `DragQueryFile` and
//! frees in `DragFinish`.

use std::collections::VecDeque;

use anyhow::Result;
use wie_cpu::CpuEngine;

use crate::WinApiState;

/// The low half of every stand-in `HDROP`; the high half counts the drops. Kept
/// in the reserved `0x6600_00xx` fake-handle range.
pub const FAKE_HDROP: u64 = 0x0000_0000_6600_00D0;

/// Drops the guest has not read yet, at most. A guest that takes no dropped
/// files never reads them.
const KEPT: usize = 4;

/// `sizeof(DROPFILES)`.
const HEADER: u32 = 20;

#[derive(Debug, Clone)]
struct Drop {
    /// The stand-in in the posted message.
    handle: u64,
    /// Guest-visible paths (`C:\…` / `D:\…`).
    files: Vec<String>,
    /// Drop point in the target window's client coordinates.
    point: (i32, i32),
    /// The real `HDROP`: a peeked message is read again when it is removed.
    block: Option<u64>,
}

/// The drops behind the posted `WM_DROPFILES` messages.
#[derive(Debug, Clone, Default)]
pub struct DragDropState {
    drops: VecDeque<Drop>,
    count: u64,
}

impl DragDropState {
    /// Keep a drop of `files` (guest paths) and return the `wParam` to post.
    pub fn set_drop(&mut self, files: Vec<String>, point: (i32, i32)) -> u64 {
        self.count = self.count.wrapping_add(1);
        let handle = FAKE_HDROP | (self.count << 32);
        if self.drops.len() == KEPT {
            drop(self.drops.pop_front());
        }
        self.drops.push_back(Drop {
            handle,
            files,
            point,
            block: None,
        });
        handle
    }

    /// The guest-visible paths of the latest drop.
    #[must_use]
    pub fn files(&self) -> &[String] {
        self.drops.back().map_or(&[], |drop| &drop.files)
    }

    /// The point of the latest drop in client coordinates.
    #[must_use]
    pub fn point(&self) -> (i32, i32) {
        self.drops.back().map_or((0, 0), |drop| drop.point)
    }
}

/// The `DROPFILES` block of a drop: the header, then each path and an empty one,
/// all NUL-terminated UTF-16.
pub(crate) fn drop_block(files: &[String], (x, y): (i32, i32)) -> Vec<u8> {
    let mut block = Vec::new();
    block.extend_from_slice(&HEADER.to_le_bytes()); // pFiles
    block.extend_from_slice(&x.to_le_bytes());
    block.extend_from_slice(&y.to_le_bytes());
    block.extend_from_slice(&0_u32.to_le_bytes()); // fNC: a client-area point
    block.extend_from_slice(&1_u32.to_le_bytes()); // fWide
    for file in files {
        block.extend(file.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
    }
    block.extend_from_slice(&0_u16.to_le_bytes());
    block
}

/// The paths in a `DROPFILES` block, wide or not.
pub(crate) fn files_of_drop(block: &[u8]) -> Vec<String> {
    let dword = |at: usize| {
        let bytes = block.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    };
    let start = dword(0).and_then(|at| usize::try_from(at).ok());
    let list = start.and_then(|at| block.get(at..)).unwrap_or_default();
    let text = if dword(16).unwrap_or(0) != 0 {
        let units = list.as_chunks::<2>().0.iter();
        String::from_utf16_lossy(&units.map(|b| u16::from_le_bytes(*b)).collect::<Vec<_>>())
    } else {
        list.split(|&byte| byte == 0)
            .map(crate::guest_string::decode_ansi_lossy)
            .collect::<Vec<_>>()
            .join("\0")
    };
    let files = text.split('\0').take_while(|file| !file.is_empty());
    files.map(str::to_owned).collect()
}

/// The real `HDROP` for a stand-in; 0 for a drop that is no longer kept.
pub(crate) fn guest_hdrop(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    handle: u64,
) -> Result<u64> {
    let mut drops = state.drag_drop().drops.iter();
    let Some(drop) = drops.find(|drop| drop.handle == handle) else {
        return Ok(0);
    };
    if let Some(block) = drop.block {
        return Ok(block);
    }
    let bytes = drop_block(&drop.files, drop.point);
    let block = crate::guest_heap::alloc_bytes(engine, state, &bytes)?;
    let mut drops = state.drag_drop().drops.iter_mut();
    if let Some(drop) = drops.find(|drop| drop.handle == handle) {
        drop.block = Some(block);
    }
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes `DragQueryFileW` reads, against the `DROPFILES` of shlobj.h.
    #[test]
    fn a_drop_block_lists_every_file() {
        let block = drop_block(&["C:\\a".to_owned(), "D:\\é".to_owned()], (7, 9));
        let dword = |at: usize| block.get(at..at + 4).map(|b| b.to_vec());
        assert_eq!(dword(0), Some(vec![20, 0, 0, 0]));
        assert_eq!(dword(4), Some(vec![7, 0, 0, 0]));
        assert_eq!(dword(8), Some(vec![9, 0, 0, 0]));
        assert_eq!(dword(16), Some(vec![1, 0, 0, 0]), "wide");
        let units: Vec<u16> = block[20..]
            .chunks(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(String::from_utf16_lossy(&units), "C:\\a\0D:\\é\0\0");
        assert_eq!(files_of_drop(&block), ["C:\\a", "D:\\é"]);
        assert_eq!(files_of_drop(&block[..18]), [String::new(); 0]);
    }

    #[test]
    fn each_drop_has_its_own_handle() {
        let mut state = DragDropState::default();
        let first = state.set_drop(vec!["C:\\a".to_owned()], (0, 0));
        let second = state.set_drop(vec!["C:\\b".to_owned()], (0, 0));
        assert_ne!(first, second);
        assert_eq!(first & 0xFFFF_FFFF, FAKE_HDROP);
        assert_eq!(state.files(), ["C:\\b".to_owned()]);
    }
}
