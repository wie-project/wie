//! Shared guest WndProc enter/leave helpers (session + dual-trace).

use anyhow::{Context, Result};
use wie_cpu::CpuEngine;
use wie_winapi::port::{GuestCallbackRequest, InitOnceCallbackRequest, OuterReturn};

/// Set up Win64 frame + args and transfer control to a guest WndProc.
///
/// Returns the outer API `RSP` (to restore on trampoline return).
///
/// Stack below the original host-API frame:
/// ```text
/// [dispatch_rsp]      return address of outer API caller
/// [dispatch_rsp-8]    alignment padding
/// [dispatch_rsp-0x28] 32-byte shadow space
/// [dispatch_rsp-0x30] trampoline return address  ← new RSP / WndProc entry
/// ```
pub(crate) fn install_guest_callback_frame(
    engine: &mut dyn CpuEngine,
    request: &GuestCallbackRequest,
    trampoline: u64,
) -> Result<u64> {
    let dispatch_rsp = engine
        .read_rsp()
        .context("failed to read RSP before guest callback")?;
    install_guest_callback_continuation_frame(engine, request, trampoline, dispatch_rsp)?;
    Ok(dispatch_rsp)
}

/// Re-enter a guest WndProc on an outer API frame that is already in flight.
///
/// `CreateWindowEx` chains `WM_NCCREATE` → `WM_CREATE` on ONE outer frame: the
/// follow-up is installed relative to the ORIGINAL `dispatch_rsp` (not the RSP
/// the guest's `ret` left behind) and completes the same outer API, so the
/// guest never sees a second `CreateWindowEx` frame.
pub(crate) fn install_guest_callback_continuation_frame(
    engine: &mut dyn CpuEngine,
    request: &GuestCallbackRequest,
    trampoline: u64,
    dispatch_rsp: u64,
) -> Result<()> {
    write_callback_frame(
        engine,
        trampoline,
        dispatch_rsp,
        [
            request.window_handle,
            u64::from(request.message),
            request.word_parameter,
            request.long_parameter,
        ],
        request.callback_address,
    )
}

/// Set up a Win64 frame + args for one callback of the enumeration `id`.
///
/// A `MONITORENUMPROC` takes its arguments in the order of a WndProc. The
/// others are packed for a `FONTENUMPROC`:
/// The enumeration callback ABI is `(lpelfe, lpntme, FontType, lParam)` in
/// RCX/RDX/R8/R9 — the `lpntme` pointer must cross RDX in full 64 bits, which
/// the WndProc bridge (RDX = 32-bit message) cannot. The request packs the
/// args as `window_handle = lpelfe`, `word_parameter = lpntme`, `message =
/// FontType`, `long_parameter = lParam`.
///
/// `dispatch_rsp` is the RSP the frame is installed relative to. For the first
/// callback it is the current RSP; for a continuation it is the ORIGINAL outer
/// API RSP (so the final completion restores the true outer frame even though
/// each re-entry grows the stack down by 0x30).
pub(crate) fn install_guest_enum_callback_frame(
    engine: &mut dyn CpuEngine,
    request: &GuestCallbackRequest,
    id: u64,
    trampoline: u64,
    dispatch_rsp: u64,
) -> Result<()> {
    if wie_winapi::port::walks_displays(id) {
        return install_guest_callback_continuation_frame(
            engine,
            request,
            trampoline,
            dispatch_rsp,
        );
    }
    write_callback_frame(
        engine,
        trampoline,
        dispatch_rsp,
        [
            request.window_handle,
            request.word_parameter,
            u64::from(request.message),
            request.long_parameter,
        ],
        request.callback_address,
    )
}

/// Shared Win64 callback-frame writer: write the trampoline return address,
/// clear the shadow space, set RSP/args/RIP.
///
/// The extra 8 bytes at `[rsp+0x28]` (the 5th Win64 stack arg) are also zeroed
/// so a `LPTIMECALLBACK` (`uTimerID, uMsg, dwUser, dw1, dw2`) sees `dw2 == 0`
/// without a dedicated timer frame. The slot is padding for 4-arg WndProcs and
/// harmless to zero there.
fn write_callback_frame(
    engine: &mut dyn CpuEngine,
    trampoline: u64,
    dispatch_rsp: u64,
    args: [u64; 4],
    callback_address: u64,
) -> Result<()> {
    // 0x30 keeps WndProc entry RSP ≡ 8 (mod 16) when the outer API entry
    // was itself 8-aligned, matching the Win64 ABI.
    let frame_rsp = dispatch_rsp
        .checked_sub(0x30)
        .context("guest callback stack frame underflow")?;

    engine
        .mem_write(frame_rsp, &trampoline.to_le_bytes())
        .context("failed to write guest callback trampoline return address")?;

    let shadow_address = frame_rsp
        .checked_add(8)
        .context("guest callback shadow space address overflow")?;

    engine
        .mem_write(shadow_address, &[0_u8; 0x20])
        .context("failed to clear guest callback shadow space")?;

    // 5th stack arg slot for timer callbacks (`dw2`): zeroed for all callbacks
    // (padding for WndProc, required zero for `timeSetEvent`).
    let stack_arg_addr = frame_rsp
        .checked_add(0x28)
        .context("guest callback stack arg address overflow")?;
    engine
        .mem_write(stack_arg_addr, &0_u64.to_le_bytes())
        .context("failed to clear guest callback stack arg")?;

    engine
        .write_rsp(frame_rsp)
        .context("failed to set RSP for guest callback")?;
    engine
        .write_rcx(args[0])
        .context("failed to set RCX for guest callback")?;
    engine
        .write_rdx(args[1])
        .context("failed to set RDX for guest callback")?;
    engine
        .write_r8(args[2])
        .context("failed to set R8 for guest callback")?;
    engine
        .write_r9(args[3])
        .context("failed to set R9 for guest callback")?;
    engine
        .write_rip(callback_address)
        .context("failed to set RIP for guest callback")?;

    Ok(())
}

/// Set up a Win64 frame + args for a guest `INIT_ONCE_FN` callback.
///
/// The callback ABI is `(PINIT_ONCE, PVOID Parameter, PVOID *Context)` in
/// RCX/RDX/R8, and every one of the three is a full 64-bit pointer — which is
/// why [`crate::session::pump`] routes it through its own request type instead
/// of the WndProc packing. R9 is unused and zeroed by the shared frame writer.
///
/// Returns the outer API `RSP` (to restore on trampoline return), like
/// [`install_guest_callback_frame`].
pub(crate) fn install_guest_init_once_frame(
    engine: &mut dyn CpuEngine,
    request: &InitOnceCallbackRequest,
    trampoline: u64,
) -> Result<u64> {
    let dispatch_rsp = engine
        .read_rsp()
        .context("failed to read RSP before InitOnce callback")?;
    write_callback_frame(
        engine,
        trampoline,
        dispatch_rsp,
        [
            request.init_once_va,
            request.parameter,
            request.context_out_va,
            0,
        ],
        request.callback_address,
    )?;
    Ok(dispatch_rsp)
}

/// CreateWindowEx returns the HWND unless WM_CREATE returned -1.
#[must_use]
pub(crate) fn create_window_return_value(lresult: u64, outer_return: OuterReturn) -> u64 {
    match outer_return {
        OuterReturn::CreateWindow(hwnd) => {
            let low = u32::try_from(lresult & 0xffff_ffff).unwrap_or(0);
            let create_status = i32::from_ne_bytes(low.to_ne_bytes());
            if create_status == -1 { 0 } else { hwnd }
        }
        // WM_NCCREATE said FALSE: the runtime installed no WM_CREATE, so the
        // creation fails and CreateWindowEx returns NULL.
        OuterReturn::NcCreateThenCreate { .. } => 0,
        OuterReturn::Fixed(value) | OuterReturn::Showing { result: value, .. } => value,
        OuterReturn::Destroying(_) | OuterReturn::MovedThenShow { .. } => 1,
        OuterReturn::FileOk(_) => wie_winapi::port::file_dialog_show_result(lresult),
        // These complete no API: the result goes on as it is, to a follow-up if any.
        OuterReturn::Passthrough
        | OuterReturn::TitlePress(_)
        | OuterReturn::DialogMessage { .. }
        | OuterReturn::FrameQuery(_)
        | OuterReturn::HitTest { .. }
        | OuterReturn::CallAgain { .. } => lresult,
    }
}

/// Restore outer API frame and return from the host API after WndProc finishes.
///
/// Returns `(return_value, return_address)`.
pub(crate) fn finish_guest_callback(
    engine: &mut dyn CpuEngine,
    dispatch_rsp: u64,
    outer_return: OuterReturn,
) -> Result<(u64, u64)> {
    let lresult = engine
        .read_rax()
        .context("failed to read LRESULT from guest callback")?;
    if let OuterReturn::CallAgain { api, arguments } = outer_return {
        engine.write_rsp(dispatch_rsp)?;
        let [rcx, rdx, r8, r9] = arguments;
        engine.write_rcx(rcx)?;
        engine.write_rdx(rdx)?;
        engine.write_r8(r8)?;
        engine.write_r9(r9)?;
        engine.write_rip(api)?;
        return Ok((lresult, api));
    }
    let return_value = create_window_return_value(lresult, outer_return);

    engine
        .write_rsp(dispatch_rsp)
        .context("failed to restore RSP for outer API completion")?;

    let return_address = engine
        .return_from_win64_api(return_value)
        .context("failed to return from outer API after guest callback")?;

    Ok((return_value, return_address))
}

#[cfg(test)]
mod tests {
    use super::{
        create_window_return_value, install_guest_callback_continuation_frame,
        install_guest_enum_callback_frame,
    };
    use std::collections::HashMap;
    use wie_cpu::{CpuEngine, CpuError, RwxPerms};
    use wie_winapi::port::{GuestCallbackRequest, OuterReturn};

    /// `WM_CREATE` (winuser.h) — the wie-winapi alias is crate-private, so the
    /// runtime tests name the message themselves.
    const WM_CREATE: u32 = 0x0001;

    /// Handle / addresses the `CreateWindowEx` chain tests use.
    const HWND: u64 = 0x1234;
    const WNDPROC: u64 = 0x1400_1000;
    const CS_VA: u64 = 0x9000;
    /// Outer API frame the chain starts from.
    const DISPATCH_RSP: u64 = 0x1000;
    const TRAMPOLINE: u64 = 0x1400_2000;

    fn chained() -> OuterReturn {
        OuterReturn::NcCreateThenCreate {
            hwnd: HWND,
            callback_address: WNDPROC,
            cs_va: CS_VA,
            unicode: true,
        }
    }

    /// A FALSE `WM_NCCREATE` aborts the creation: no `WM_CREATE` is owed and
    /// `CreateWindowEx` returns NULL.
    #[test]
    fn nc_create_false_aborts_creation_with_null() {
        let outer_return = chained();
        assert!(
            outer_return.nc_create_follow_up(0).is_none(),
            "FALSE owes no WM_CREATE"
        );
        assert_eq!(
            create_window_return_value(0, outer_return),
            0,
            "an aborted creation returns NULL from CreateWindowEx"
        );
    }

    /// A TRUE `WM_NCCREATE` chains into `WM_CREATE`, whose own return value
    /// completes `CreateWindowEx` with the new HWND.
    #[test]
    fn nc_create_true_chains_into_wm_create() {
        let follow_up = chained()
            .nc_create_follow_up(1)
            .expect("TRUE owes the WM_CREATE follow-up");
        assert_eq!(follow_up.message, WM_CREATE);
        assert_eq!(follow_up.window_handle, HWND);
        assert_eq!(follow_up.callback_address, WNDPROC);
        assert_eq!(follow_up.word_parameter, 0);
        assert_eq!(follow_up.long_parameter, CS_VA);
        assert!(follow_up.unicode);
        assert_eq!(follow_up.outer_return, OuterReturn::CreateWindow(HWND));
        assert_eq!(
            create_window_return_value(0, follow_up.outer_return),
            HWND,
            "WM_CREATE returning 0 still yields the HWND"
        );
    }

    /// The follow-up frame REPLACES the `WM_NCCREATE` frame on the outer API
    /// (`dispatch_rsp - 0x30`, not one frame further down), with the WM_CREATE
    /// register contract.
    #[test]
    fn follow_up_reinstalls_the_outer_frame() {
        let follow_up = chained()
            .nc_create_follow_up(1)
            .expect("TRUE owes the WM_CREATE follow-up");
        let mut engine = FrameEngine::default();
        install_guest_callback_continuation_frame(
            &mut engine,
            &follow_up,
            TRAMPOLINE,
            DISPATCH_RSP,
        )
        .expect("frame install");

        assert_eq!(engine.rsp, DISPATCH_RSP - 0x30, "one frame, not two");
        assert_eq!(
            engine.read_u64(DISPATCH_RSP - 0x30),
            TRAMPOLINE,
            "the frame returns through the callback trampoline"
        );
        assert_eq!(engine.rip, WNDPROC);
        assert_eq!(engine.rcx, HWND, "hwnd");
        assert_eq!(engine.rdx, u64::from(WM_CREATE), "message");
        assert_eq!(engine.r8, 0, "wParam");
        assert_eq!(engine.r9, CS_VA, "lParam");
    }

    /// The pointer a `MONITORENUMPROC` takes in R8 arrives whole, and a
    /// `FONTENUMPROC` and a `WNDENUMPROC` keep their own order.
    #[test]
    fn a_display_walk_and_a_font_enumeration_order_their_arguments() {
        let request = GuestCallbackRequest {
            callback_address: WNDPROC,
            window_handle: 1,
            message: 2,
            word_parameter: 0x4_0000_0003,
            long_parameter: 4,
            unicode: true,
            outer_return: OuterReturn::Passthrough,
        };
        let arguments = |id| {
            let mut engine = FrameEngine::default();
            install_guest_enum_callback_frame(&mut engine, &request, id, TRAMPOLINE, DISPATCH_RSP)
                .expect("frame install");
            [engine.rcx, engine.rdx, engine.r8, engine.r9]
        };
        assert_eq!(arguments(1 << 61), [1, 2, 0x4_0000_0003, 4]);
        for others in [1, 1 << 62] {
            assert_eq!(arguments(others), [1, 0x4_0000_0003, 2, 4]);
        }
    }

    /// Minimal `CpuEngine` recording guest memory and the frame registers.
    #[derive(Default)]
    struct FrameEngine {
        mem: HashMap<u64, u8>,
        rip: u64,
        rsp: u64,
        rax: u64,
        rcx: u64,
        rdx: u64,
        r8: u64,
        r9: u64,
    }

    impl FrameEngine {
        /// Little-endian `u64` at `address` (absent bytes read as 0).
        fn read_u64(&self, address: u64) -> u64 {
            let mut raw = [0_u8; 8];
            for (index, byte) in raw.iter_mut().enumerate() {
                *byte = self
                    .mem
                    .get(&address.wrapping_add(index as u64))
                    .copied()
                    .unwrap_or(0);
            }
            u64::from_le_bytes(raw)
        }
    }

    impl CpuEngine for FrameEngine {
        fn mem_map(
            &mut self,
            _address: u64,
            _size: usize,
            _perms: RwxPerms,
        ) -> Result<(), CpuError> {
            Ok(())
        }
        fn mem_write(&mut self, address: u64, bytes: &[u8]) -> Result<(), CpuError> {
            for (index, byte) in bytes.iter().enumerate() {
                self.mem.insert(address.wrapping_add(index as u64), *byte);
            }
            Ok(())
        }
        fn mem_read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), CpuError> {
            for (index, byte) in bytes.iter_mut().enumerate() {
                *byte = self
                    .mem
                    .get(&address.wrapping_add(index as u64))
                    .copied()
                    .unwrap_or(0);
            }
            Ok(())
        }
        fn install_runtime_hooks(
            &mut self,
            _hook_begin: u64,
            _hook_end: u64,
            _stop_bitmap: std::sync::Arc<[u8]>,
        ) -> Result<(), CpuError> {
            Ok(())
        }
        fn run_until_stop(
            &mut self,
            _begin: u64,
            _until: u64,
            _timeout: u64,
            _count: usize,
            _hook_begin: u64,
            _hook_end: u64,
        ) -> Result<wie_cpu::RunUntilHook, CpuError> {
            Err(CpuError::Message("frame test runs no guest code".into()))
        }
        fn read_rsp(&mut self) -> Result<u64, CpuError> {
            Ok(self.rsp)
        }
        fn write_rsp(&mut self, value: u64) -> Result<(), CpuError> {
            self.rsp = value;
            Ok(())
        }
        fn read_rcx(&mut self) -> Result<u64, CpuError> {
            Ok(self.rcx)
        }
        fn write_rcx(&mut self, value: u64) -> Result<(), CpuError> {
            self.rcx = value;
            Ok(())
        }
        fn read_rdx(&mut self) -> Result<u64, CpuError> {
            Ok(self.rdx)
        }
        fn write_rdx(&mut self, value: u64) -> Result<(), CpuError> {
            self.rdx = value;
            Ok(())
        }
        fn read_r8(&mut self) -> Result<u64, CpuError> {
            Ok(self.r8)
        }
        fn write_r8(&mut self, value: u64) -> Result<(), CpuError> {
            self.r8 = value;
            Ok(())
        }
        fn read_r9(&mut self) -> Result<u64, CpuError> {
            Ok(self.r9)
        }
        fn write_r9(&mut self, value: u64) -> Result<(), CpuError> {
            self.r9 = value;
            Ok(())
        }
        fn read_rip(&mut self) -> Result<u64, CpuError> {
            Ok(self.rip)
        }
        fn write_rip(&mut self, value: u64) -> Result<(), CpuError> {
            self.rip = value;
            Ok(())
        }
        fn read_rax(&mut self) -> Result<u64, CpuError> {
            Ok(self.rax)
        }
        fn write_rax(&mut self, value: u64) -> Result<(), CpuError> {
            self.rax = value;
            Ok(())
        }
        fn read_rbx(&mut self) -> Result<u64, CpuError> {
            Ok(0)
        }
        fn read_r12(&mut self) -> Result<u64, CpuError> {
            Ok(0)
        }
        fn return_from_win64_api(&mut self, rax: u64) -> Result<u64, CpuError> {
            self.rax = rax;
            Ok(0)
        }
    }
}
