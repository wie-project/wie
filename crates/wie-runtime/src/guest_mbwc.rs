//! Guest acceleration for `MultiByteToWideChar` (single-byte code pages).
//!
//! ## Design (program-agnostic)
//!
//! Many PE binaries call `MultiByteToWideChar` heavily for ACP/ANSI paths. For
//! single-byte code pages (CP_ACP=0, 1252, 437) each input byte maps to one
//! UTF-16 code unit via zero-extension. Multi-byte pages (CP_UTF8=65001, …)
//! fall back to the host handler.

use crate::asm_utils::{patch_rel8, patch_rel32};
use crate::hooks::RuntimeFakeApiEntry;
use crate::memory::RuntimeMemoryLayout;
use anyhow::{Context, Result};
use wie_winapi::port::{WinApiId, encode_alias};

/// Guest `MultiByteToWideChar` helper placement for the single-byte path.
#[derive(Debug, Clone)]
pub(crate) struct GuestMbwcConfig {
    /// Guest VA of the in-guest expand helper body.
    pub impl_va: u64,
    /// Hooked fake VA the helper jumps to for multi-byte pages.
    pub fallback_va: u64,
}

impl GuestMbwcConfig {
    #[must_use]
    pub(crate) fn from_layout(layout: &RuntimeMemoryLayout) -> Self {
        Self {
            impl_va: layout.guest_mbwc_code.base,
            fallback_va: encode_alias(WinApiId::Kernel32Multibytetowidechar),
        }
    }
}

pub(crate) fn install_guest_mbwc(
    engine: &mut dyn wie_cpu::CpuEngine,
    entries: &[RuntimeFakeApiEntry],
    stop_bitmap: &mut [u8],
    layout: &RuntimeMemoryLayout,
) -> Result<GuestMbwcConfig> {
    let config = GuestMbwcConfig::from_layout(layout);
    write_mbwc_impl(engine, &config)?;

    // Default OFF: per-character expand in Unicorn is slower wall-clock than one
    // host stop + bulk mem_write for WIE's CP_UTF8 traffic. Opt in with WIE_GUEST_MBWC=1.
    let rewire = crate::knobs::guest_mbwc_rewire();
    if rewire {
        crate::guest_rewire::FakeApiRewire {
            engine,
            entries,
            stop_bitmap,
            fake_api_base: layout.fake_api.base,
            fake_api_size: layout.fake_api.size,
        }
        .rewire("KERNEL32.dll", "MultiByteToWideChar", config.impl_va)?;
    }

    tracing::debug!(
        rewire,
        impl_va = format_args!("{:#x}", config.impl_va),
        "installed guest MultiByteToWideChar acceleration"
    );
    Ok(config)
}

fn write_mbwc_impl(engine: &mut dyn wie_cpu::CpuEngine, config: &GuestMbwcConfig) -> Result<()> {
    // Win64: RCX=CodePage, RDX=dwFlags, R8=lpMultiByteStr, R9=cbMultiByte
    // stack @ entry: lpWideCharStr +0x28, cchWideChar +0x30
    // push rbx,rsi,rdi,r12 → +0x20 → args at +0x48 / +0x50
    // r10d=codepage, r12=cbMultiByte, r11b=1 if UTF-8 needs ASCII check

    let mut code_bytes = Vec::new();
    code_bytes.extend_from_slice(&[0x53, 0x56, 0x57, 0x41, 0x54]); // rbx rsi rdi r12
    code_bytes.extend_from_slice(&[0x41, 0x89, 0xca]); // r10d = ecx
    code_bytes.extend_from_slice(&[0x4d, 0x89, 0xcc]); // r12 = r9

    // Classify CP → r11b: 0=SBCS ok, 1=UTF-8 (ASCII-only), else fallback
    code_bytes.extend_from_slice(&[0x41, 0x83, 0xfa, 0x04]); // cmp r10d, 4
    let jb_sbcs = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x82, 0, 0, 0, 0]); // jb → sbcs_flag
    code_bytes.extend_from_slice(&[0x41, 0x81, 0xfa]);
    code_bytes.extend_from_slice(&1252_u32.to_le_bytes());
    let je_1252 = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]);
    code_bytes.extend_from_slice(&[0x41, 0x81, 0xfa]);
    code_bytes.extend_from_slice(&437_u32.to_le_bytes());
    let je_437 = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]);
    code_bytes.extend_from_slice(&[0x41, 0x81, 0xfa]);
    code_bytes.extend_from_slice(&65001_u32.to_le_bytes());
    let je_utf8 = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]);
    let j_fb0 = code_bytes.len();
    code_bytes.extend_from_slice(&[0xe9, 0, 0, 0, 0]);

    let sbcs_flag = code_bytes.len();
    code_bytes.extend_from_slice(&[0x41, 0xb3, 0x00]); // mov r11b, 0
    let j_got_flag = code_bytes.len();
    code_bytes.extend_from_slice(&[0xeb, 0x00]);

    let utf8_flag = code_bytes.len();
    code_bytes.extend_from_slice(&[0x41, 0xb3, 0x01]); // mov r11b, 1

    let got_flag = code_bytes.len();
    code_bytes.extend_from_slice(&[0x4c, 0x89, 0xc6]); // rsi = r8 src
    code_bytes.extend_from_slice(&[0x48, 0x85, 0xf6]);
    let jz_src0 = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]);

    code_bytes.extend_from_slice(&[0x41, 0x83, 0xfc, 0xff]); // cmp r12d, -1
    let jne_fixed = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x85, 0, 0, 0, 0]);

    code_bytes.extend_from_slice(&[0x31, 0xdb]);
    let sl_loop = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0xb6, 0x04, 0x1e]);
    code_bytes.extend_from_slice(&[0x48, 0xff, 0xc3]);
    code_bytes.extend_from_slice(&[0x84, 0xc0]);
    let jnz_sl = code_bytes.len();
    code_bytes.extend_from_slice(&[0x75, 0x00]);
    code_bytes.extend_from_slice(&[0x48, 0x81, 0xfb]);
    code_bytes.extend_from_slice(&32768_u32.to_le_bytes());
    let ja_long = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x87, 0, 0, 0, 0]);
    let j_hlen = code_bytes.len();
    code_bytes.extend_from_slice(&[0xe9, 0, 0, 0, 0]);

    let fixed = code_bytes.len();
    code_bytes.extend_from_slice(&[0x45, 0x85, 0xe4]);
    let js_neg = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x88, 0, 0, 0, 0]);
    code_bytes.extend_from_slice(&[0x44, 0x89, 0xe3]);
    code_bytes.extend_from_slice(&[0x85, 0xdb]);
    let jz_zlen = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]);

    let hlen = code_bytes.len();
    // UTF-8: reject if any high bit in [rsi, rsi+rbx)
    code_bytes.extend_from_slice(&[0x45, 0x84, 0xdb]); // test r11b, r11b
    let jz_skip_ascii = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]);
    code_bytes.extend_from_slice(&[0x51]); // push rcx
    code_bytes.extend_from_slice(&[0x48, 0x89, 0xd9]); // rcx = len
    code_bytes.extend_from_slice(&[0x48, 0x89, 0xf0]); // rax = src
    let asc = code_bytes.len();
    code_bytes.extend_from_slice(&[0xf6, 0x00, 0x80]); // test byte [rax], 0x80
    let jnz_non_ascii = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x85, 0, 0, 0, 0]); // jnz → pop+fallback
    code_bytes.extend_from_slice(&[0x48, 0xff, 0xc0]); // inc rax
    code_bytes.extend_from_slice(&[0x48, 0xff, 0xc9]); // dec rcx
    let jnz_asc = code_bytes.len();
    code_bytes.extend_from_slice(&[0x75, 0x00]);
    code_bytes.push(0x59); // pop rcx
    let j_after_asc = code_bytes.len();
    code_bytes.extend_from_slice(&[0xeb, 0x00]);

    let non_ascii = code_bytes.len();
    code_bytes.push(0x59); // pop rcx
    let j_fb_utf8 = code_bytes.len();
    code_bytes.extend_from_slice(&[0xe9, 0, 0, 0, 0]);

    let after_asc = code_bytes.len();
    // dest / cch
    code_bytes.extend_from_slice(&[0x4c, 0x8b, 0x4c, 0x24, 0x48]);
    code_bytes.extend_from_slice(&[0x44, 0x8b, 0x5c, 0x24, 0x50]);

    code_bytes.extend_from_slice(&[0x4d, 0x85, 0xc9]);
    let jz_rlen = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]);
    code_bytes.extend_from_slice(&[0x45, 0x85, 0xdb]);
    let jz_rlen2 = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]);

    code_bytes.extend_from_slice(&[0x44, 0x39, 0xdb]);
    let ja_small = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0x87, 0, 0, 0, 0]);

    code_bytes.extend_from_slice(&[0x48, 0x89, 0xd9]);
    code_bytes.extend_from_slice(&[0x4c, 0x89, 0xcf]);
    code_bytes.push(0xfc);
    let exp = code_bytes.len();
    code_bytes.extend_from_slice(&[0x0f, 0xb6, 0x06]);
    code_bytes.extend_from_slice(&[0x48, 0xff, 0xc6]);
    code_bytes.extend_from_slice(&[0x66, 0xab]);
    code_bytes.extend_from_slice(&[0x48, 0xff, 0xc9]);
    let jnz_exp = code_bytes.len();
    code_bytes.extend_from_slice(&[0x75, 0x00]);

    let rlen = code_bytes.len();
    code_bytes.extend_from_slice(&[0x89, 0xd8]);
    code_bytes.extend_from_slice(&[0x41, 0x5c, 0x5f, 0x5e, 0x5b, 0xc3]);

    let r0 = code_bytes.len();
    code_bytes.extend_from_slice(&[0x31, 0xc0]);
    code_bytes.extend_from_slice(&[0x41, 0x5c, 0x5f, 0x5e, 0x5b, 0xc3]);

    let fb = code_bytes.len();
    code_bytes.extend_from_slice(&[0x44, 0x89, 0xd1]); // ecx = codepage
    code_bytes.extend_from_slice(&[0x4d, 0x89, 0xe1]); // r9 = cb
    code_bytes.extend_from_slice(&[0x41, 0x5c, 0x5f, 0x5e, 0x5b]);
    code_bytes.extend_from_slice(&[0x48, 0xb8]);
    code_bytes.extend_from_slice(&config.fallback_va.to_le_bytes());
    code_bytes.extend_from_slice(&[0xff, 0xe0]);

    patch_rel32(&mut code_bytes, jb_sbcs + 2, jb_sbcs + 6, sbcs_flag);
    patch_rel32(&mut code_bytes, je_1252 + 2, je_1252 + 6, sbcs_flag);
    patch_rel32(&mut code_bytes, je_437 + 2, je_437 + 6, sbcs_flag);
    patch_rel32(&mut code_bytes, je_utf8 + 2, je_utf8 + 6, utf8_flag);
    patch_rel32(&mut code_bytes, j_fb0 + 1, j_fb0 + 5, fb);
    patch_rel8(&mut code_bytes, j_got_flag + 1, j_got_flag + 2, got_flag);
    patch_rel32(&mut code_bytes, jz_src0 + 2, jz_src0 + 6, r0);
    patch_rel32(&mut code_bytes, jne_fixed + 2, jne_fixed + 6, fixed);
    patch_rel8(&mut code_bytes, jnz_sl + 1, jnz_sl + 2, sl_loop);
    patch_rel32(&mut code_bytes, ja_long + 2, ja_long + 6, fb);
    patch_rel32(&mut code_bytes, j_hlen + 1, j_hlen + 5, hlen);
    patch_rel32(&mut code_bytes, js_neg + 2, js_neg + 6, fb);
    patch_rel32(&mut code_bytes, jz_zlen + 2, jz_zlen + 6, r0);
    patch_rel32(
        &mut code_bytes,
        jz_skip_ascii + 2,
        jz_skip_ascii + 6,
        after_asc,
    );
    patch_rel32(
        &mut code_bytes,
        jnz_non_ascii + 2,
        jnz_non_ascii + 6,
        non_ascii,
    );
    patch_rel8(&mut code_bytes, jnz_asc + 1, jnz_asc + 2, asc);
    patch_rel8(&mut code_bytes, j_after_asc + 1, j_after_asc + 2, after_asc);
    patch_rel32(&mut code_bytes, j_fb_utf8 + 1, j_fb_utf8 + 5, fb);
    patch_rel32(&mut code_bytes, jz_rlen + 2, jz_rlen + 6, rlen);
    patch_rel32(&mut code_bytes, jz_rlen2 + 2, jz_rlen2 + 6, rlen);
    patch_rel32(&mut code_bytes, ja_small + 2, ja_small + 6, r0);
    patch_rel8(&mut code_bytes, jnz_exp + 1, jnz_exp + 2, exp);

    engine
        .mem_write(config.impl_va, &code_bytes)
        .context("failed to write guest MultiByteToWideChar impl")?;
    if code_bytes.len() >= 0x400 {
        anyhow::bail!("MBWC guest impl too large: {} bytes", code_bytes.len());
    }
    Ok(())
}
