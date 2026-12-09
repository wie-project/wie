//! Host handlers for `avicap32.dll`'s capture-driver enumeration.
//!
//! `avicap32.dll` stays a guest module (fetched PE); only the device-discovery
//! exports (`capGetDriverDescriptionA` / `capGetDriverDescriptionW`) are served
//! on the host through [`crate::host_exports`], backed by macOS AVFoundation
//! via `safe-media`.

use std::sync::OnceLock;

use anyhow::Result;

use crate::guest_memory::write_bytes;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// The guest module these handlers belong to.
const LIBRARY: &str = "avicap32.dll";

/// Exports of [`LIBRARY`] served by the host.
pub(crate) const EXPORTS: &[&str] = &["capGetDriverDescriptionA", "capGetDriverDescriptionW"];

/// One capture device reported by `capGetDriverDescriptionA/W`.
#[derive(Debug, Clone)]
pub(crate) struct CaptureDevice {
    pub(crate) name: String,
    pub(crate) version: String,
}

static HOST_DEVICES: OnceLock<Vec<CaptureDevice>> = OnceLock::new();

/// Is `library!name` an export of [`LIBRARY`] that a host handler serves?
#[must_use]
pub(crate) fn is_host_export(library: &str, name: &str) -> bool {
    library.eq_ignore_ascii_case(LIBRARY) && EXPORTS.iter().any(|e| e.eq_ignore_ascii_case(name))
}

/// Dispatch one of [`EXPORTS`]; `Ok(None)` for anything else.
pub(crate) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    match name.to_ascii_lowercase().as_str() {
        "capgetdriverdescriptiona" => handle_cap_get_driver_description(ctx, false).map(Some),
        "capgetdriverdescriptionw" => handle_cap_get_driver_description(ctx, true).map(Some),
        _ => Ok(None),
    }
}

/// `BOOL capGetDriverDescriptionA/W(UINT wDriverIndex, LPTSTR lpszName, INT cbName, LPTSTR lpszVer, INT cbVer)`
fn handle_cap_get_driver_description(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let index = (ctx.engine.read_rcx()? & 0xffff_ffff) as usize;
    let name_va = ctx.engine.read_rdx()?;
    let name_cap = (ctx.engine.read_r8()? & 0xffff_ffff) as i32;
    let ver_va = ctx.engine.read_r9()?;
    let ver_cap = (arg(ctx.engine, 4)? & 0xffff_ffff) as i32;

    let devices = HOST_DEVICES.get_or_init(enumerate_host_devices);
    let Some(device) = devices.get(index) else {
        let return_address = ctx.engine.return_from_win64_api(0)?;
        return Ok(WinApiHandlerResult {
            return_address,
            return_value: 0,
        });
    };

    write_driver_string(ctx, name_va, name_cap, &device.name, wide)?;
    write_driver_string(ctx, ver_va, ver_cap, &device.version, wide)?;
    let return_address = ctx.engine.return_from_win64_api(1)?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value: 1,
    })
}

fn write_driver_string(
    ctx: &mut HandlerContext<'_>,
    va: u64,
    cap: i32,
    text: &str,
    wide: bool,
) -> Result<()> {
    if va == 0 || cap <= 0 {
        return Ok(());
    }
    let cap_units = usize::try_from(cap).unwrap_or(0);
    let bytes = if wide {
        encode_utf16_bounded(text, cap_units)
    } else {
        encode_ansi_bounded(text, cap_units)
    };
    write_bytes(ctx.engine, va, &bytes)
}

/// Encode `text` as a NUL-terminated UTF-16LE buffer of at most `cap_units` WCHARs.
fn encode_utf16_bounded(text: &str, cap_units: usize) -> Vec<u8> {
    if cap_units == 0 {
        return Vec::new();
    }
    let mut units: Vec<u16> = text.encode_utf16().take(cap_units - 1).collect();
    units.push(0);
    units.iter().flat_map(|u| u.to_le_bytes()).collect()
}

/// Encode `text` as a NUL-terminated ANSI/UTF-8 byte buffer of at most `cap_bytes` bytes.
fn encode_ansi_bounded(text: &str, cap_bytes: usize) -> Vec<u8> {
    if cap_bytes == 0 {
        return Vec::new();
    }
    let mut out: Vec<u8> = text
        .bytes()
        .take(cap_bytes - 1)
        .map(|b| if b == 0 { b' ' } else { b })
        .collect();
    out.push(0);
    out
}

fn enumerate_host_devices() -> Vec<CaptureDevice> {
    #[cfg(target_os = "macos")]
    {
        safe_media::capture::video_devices()
            .into_iter()
            .map(|device| CaptureDevice {
                name: device.name,
                version: device.model,
            })
            .collect()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_served_export_matches_case_insensitively() {
        for name in EXPORTS {
            assert!(is_host_export(LIBRARY, name));
            assert!(is_host_export("AVICAP32.DLL", &name.to_lowercase()));
        }
        assert!(!is_host_export(LIBRARY, "capCreateCaptureWindowW"));
    }

    #[test]
    fn utf16_encoding_truncates_and_terminates() {
        let bytes = encode_utf16_bounded("FaceTime HD Camera", 5);
        assert_eq!(bytes.len(), 10);
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        assert_eq!(
            units,
            vec![
                u16::from(b'F'),
                u16::from(b'a'),
                u16::from(b'c'),
                u16::from(b'e'),
                0
            ]
        );
        assert_eq!(encode_utf16_bounded("abc", 1), vec![0, 0]);
    }

    #[test]
    fn ansi_encoding_truncates_and_terminates() {
        assert_eq!(encode_ansi_bounded("Camera", 4), b"Cam\0");
        assert_eq!(encode_ansi_bounded("Camera", 1), b"\0");
    }
}
