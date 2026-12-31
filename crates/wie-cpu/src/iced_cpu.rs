//! iced-x86 interpreter backend. x86-64 only.

use crate::exec::{self, HookWindow, StepResult};
use crate::mem::{GuestMemory, GuestRegion};
use crate::regs::RegFile;
use crate::{CodeHookOutcome, CpuError, InvalidMemoryAccess, RwxPerms};
use crate::{CpuEngine, RunUntilHook};
use std::sync::{Arc, RwLock};

fn lock_rd<T>(m: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    crate::lock::read_unpoisoned(m)
}

fn lock_wr<T>(m: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    crate::lock::write_unpoisoned(m)
}

const RIP_TRACE_CAP: usize = 32;
const RIP_TRACE_MASK: usize = RIP_TRACE_CAP - 1;

/// Software x86-64 CPU using iced-x86 decode + interpret.
///
/// Guest memory is shared behind `Arc<RwLock<>>` so per-thread `IcedCpu`
/// engines can read page tables and guest memory concurrently, while
/// structural mutations (map, protect, VirtualAlloc) take exclusive access.
pub struct IcedCpu {
    mem: Arc<RwLock<GuestMemory>>,
    regs: RegFile,
    hooks: Option<HookWindow>,
    rip_trace: [u64; RIP_TRACE_CAP],
    rip_trace_i: usize,
    rip_trace_n: usize,
    iced_steps: u64,
    /// Process-wide "leave guest code" request the run loop polls at its
    /// interrupt checkpoint (see [`crate::StopSignal`]). `None` until the
    /// runtime installs it.
    stop_signal: Option<crate::StopSignal>,
}

/// `WIE_ICED_REGS=1` with `WIE_REGS_RIPS=<file>` (one hex rip per line) dumps
/// `R <rip> <16 GPRs>` before every step at a listed rip. The VM engine's
/// `WIE_VM_REGS` writes the same form at unit entries, so the two streams diff
/// into the first guest state the two backends disagree on. The rip filter is
/// what keeps a multi-minute guest from writing gigabytes: only addresses the
/// VM actually entered are printed.
fn regs_filter() -> Option<&'static std::collections::HashSet<u64>> {
    None
}

/// Print one `R <rip> <16 GPRs>` line when the engine is in the state-dump mode
/// enabled by `WIE_ICED_REGS` + `WIE_REGS_RIPS`, and the rip is in that list.
/// Called from every interpreted path: this engine, and the VM backend's
/// per-instruction fallback.
pub(crate) fn debug_regs_dump(regs: &RegFile) {
    let Some(rips) = regs_filter() else {
        return;
    };
    if !rips.contains(&regs.rip) {
        return;
    }
    let mut line = format!("R {:x}", regs.rip);
    for idx in 0..16 {
        line.push_str(&format!(" {:016x}", regs.gpr(idx)));
    }
    eprintln!("{line}");
}

impl IcedCpu {
    /// Open a fresh iced interpreter with its own guest memory.
    #[must_use]
    pub fn open_x86_64() -> Self {
        Self {
            mem: Arc::new(RwLock::new(GuestMemory::new())),
            regs: RegFile::new(),
            hooks: None,
            rip_trace: [0; RIP_TRACE_CAP],
            rip_trace_i: 0,
            rip_trace_n: 0,
            iced_steps: 0,
            stop_signal: None,
        }
    }

    /// Open a per-thread iced interpreter sharing `source`'s guest memory.
    #[must_use]
    pub fn new_shared(source: &Self) -> Self {
        Self {
            mem: Arc::clone(&source.mem),
            regs: RegFile::new(),
            hooks: None,
            rip_trace: [0; RIP_TRACE_CAP],
            rip_trace_i: 0,
            rip_trace_n: 0,
            iced_steps: 0,
            stop_signal: None,
        }
    }

    /// Create a temporary IcedCpu from a shared `GuestMemory` handle, used
    /// only as a source for [`Self::new_shared`] when spawning workers.
    #[must_use]
    pub fn new_standalone_with_mem(mem: Arc<RwLock<GuestMemory>>) -> Self {
        Self {
            mem,
            regs: RegFile::new(),
            hooks: None,
            rip_trace: [0; RIP_TRACE_CAP],
            rip_trace_i: 0,
            rip_trace_n: 0,
            iced_steps: 0,
            stop_signal: None,
        }
    }

    /// Borrow the shared guest memory handle.
    #[must_use]
    pub fn guest_mem_arc(&self) -> &Arc<RwLock<GuestMemory>> {
        &self.mem
    }

    /// Total interpreter steps retired.
    #[must_use]
    pub fn iced_steps(&self) -> u64 {
        self.iced_steps
    }

    fn push_rip_trace(&mut self, rip: u64) {
        let i = self.rip_trace_i & RIP_TRACE_MASK;
        if let Some(slot) = self.rip_trace.get_mut(i) {
            *slot = rip;
        }
        self.rip_trace_i = self.rip_trace_i.wrapping_add(1);
        if self.rip_trace_n < RIP_TRACE_CAP {
            self.rip_trace_n = self.rip_trace_n.saturating_add(1);
        }
    }

    #[must_use]
    pub fn rip_trace_vec(&self) -> Vec<u64> {
        let n = self.rip_trace_n;
        let mut out = Vec::with_capacity(n);
        let start = self.rip_trace_i.wrapping_sub(n);
        for k in 0..n {
            let idx = start.wrapping_add(k) & RIP_TRACE_MASK;
            if let Some(&r) = self.rip_trace.get(idx) {
                out.push(r);
            }
        }
        out
    }

    /// Borrow the register file.
    #[must_use]
    pub fn regs(&self) -> &RegFile {
        &self.regs
    }

    /// Borrow the register file mutably.
    pub fn regs_mut(&mut self) -> &mut RegFile {
        &mut self.regs
    }

    pub(crate) fn step_once_result(&mut self) -> Result<StepResult, CpuError> {
        self.push_rip_trace(self.regs.rip);
        debug_regs_dump(&self.regs);
        let hook = self.hooks.as_ref();
        let mem_guard = lock_rd(&self.mem);
        let result = exec::step(&mem_guard, &mut self.regs, hook)?;
        drop(mem_guard);
        if matches!(result, StepResult::Continue) {
            self.iced_steps = self.iced_steps.saturating_add(1);
        }
        Ok(result)
    }

    pub fn step_once(&mut self) -> Result<(), CpuError> {
        match self.step_once_result()? {
            StepResult::Continue => Ok(()),
            StepResult::HostStop { address, .. } => {
                Err(CpuError::Message(format!("host_stop at {address:#x}")))
            }
            StepResult::InvalidMemory(inv) => Err(CpuError::Message(format!(
                "invalid memory {} at {:#x} size={}",
                inv.access_type.as_i32(),
                inv.address,
                inv.size
            ))),
            StepResult::Trap { exception_code } => Err(CpuError::Message(format!(
                "guest trap {exception_code:#010x} at {:#x}",
                self.regs.rip
            ))),
        }
    }
}

impl CpuEngine for IcedCpu {
    fn mem_map(&mut self, address: u64, size: usize, perms: RwxPerms) -> Result<(), CpuError> {
        lock_wr(&self.mem).map(address, size, perms)
    }

    fn mem_write(&mut self, address: u64, bytes: &[u8]) -> Result<(), CpuError> {
        lock_rd(&self.mem).write(address, bytes)
    }

    fn mem_read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), CpuError> {
        lock_rd(&self.mem).read(address, bytes)
    }

    fn host_span(&mut self, address: u64, len: usize, write: bool) -> Option<*mut u8> {
        lock_rd(&self.mem).host_span(address, len, write)
    }

    fn host_slice(&self, address: u64, len: usize) -> Option<&[u8]> {
        if len == 0 {
            return Some(&[]);
        }
        let ptr = lock_rd(&self.mem).host_span(address, len, false)?;
        // SAFETY: `host_span` validated `len` readable bytes in one arena. The
        // mmap arena outlives the read guard, and the returned lifetime is tied
        // to `&self`, so the borrow checker rules out any `&mut self` unmapping
        // while the slice is alive.
        #[expect(unsafe_code)]
        Some(unsafe { std::slice::from_raw_parts(ptr, len) })
    }

    fn host_slice_mut(&self, address: u64, len: usize) -> Option<&mut [u8]> {
        if len == 0 {
            return Some(&mut []);
        }
        let ptr = lock_rd(&self.mem).host_span(address, len, true)?;
        // SAFETY: as `host_slice` above, with `host_span(.., write=true)`
        // additionally denying executable spans, so the slice can never alias
        // guest code and needs no SMC invalidation.
        #[expect(unsafe_code)]
        Some(unsafe { std::slice::from_raw_parts_mut(ptr, len) })
    }

    fn mem_atomic_swap_u32(&mut self, address: u64, value: u32) -> Result<u32, CpuError> {
        lock_rd(&self.mem).atomic_swap_u32(address, value)
    }

    fn mem_atomic_cas_u64(
        &mut self,
        address: u64,
        expected: u64,
        new: u64,
    ) -> Result<(bool, u64), CpuError> {
        lock_rd(&self.mem).atomic_cas_u64(address, expected, new)
    }

    fn mem_atomic_cas_u128(
        &mut self,
        address: u64,
        expected: u128,
        new: u128,
    ) -> Result<(bool, u128), CpuError> {
        lock_rd(&self.mem).atomic_cas_u128(address, expected, new)
    }

    fn mem_atomic_i32(
        &mut self,
        address: u64,
        op: &mut dyn FnMut(&std::sync::atomic::AtomicI32) -> i32,
    ) -> Result<i32, CpuError> {
        lock_rd(&self.mem).atomic_with_i32(address, op)
    }

    fn mem_atomic_i64(
        &mut self,
        address: u64,
        op: &mut dyn FnMut(&std::sync::atomic::AtomicI64) -> i64,
    ) -> Result<i64, CpuError> {
        lock_rd(&self.mem).atomic_with_i64(address, op)
    }

    fn mem_copy(&mut self, dst: u64, src: u64, len: usize) -> bool {
        lock_rd(&self.mem).mem_copy(dst, src, len)
    }

    fn mem_fill(&mut self, address: u64, byte: u8, len: usize) -> bool {
        lock_rd(&self.mem).mem_fill(address, byte, len)
    }

    fn mem_discard(&mut self, address: u64, len: usize) -> bool {
        lock_wr(&self.mem).mem_discard(address, len, &mut |_, replace| replace())
    }

    fn mem_generation(&self) -> u64 {
        lock_rd(&self.mem).generation()
    }

    fn virtual_alloc(
        &mut self,
        addr: u64,
        size: usize,
        alloc_type: u32,
        protect: u32,
    ) -> Result<u64, CpuError> {
        lock_wr(&self.mem).virtual_alloc(addr, size, alloc_type, protect)
    }

    fn virtual_alloc_with_requirements(
        &mut self,
        addr: u64,
        size: usize,
        alloc_type: u32,
        protect: u32,
        lowest: u64,
        highest: u64,
        alignment: u64,
    ) -> Result<u64, CpuError> {
        lock_wr(&self.mem).virtual_alloc_with_requirements(
            addr, size, alloc_type, protect, lowest, highest, alignment,
        )
    }

    fn virtual_free(&mut self, addr: u64, size: usize, free_type: u32) -> Result<(), CpuError> {
        lock_wr(&self.mem).virtual_free(addr, size, free_type, &mut |_, replace| replace())
    }

    fn virtual_protect(
        &mut self,
        addr: u64,
        size: usize,
        new_protect: u32,
    ) -> Result<u32, CpuError> {
        lock_wr(&self.mem).virtual_protect(addr, size, new_protect)
    }

    fn virtual_query(&self, addr: u64) -> crate::MemoryBasicInformation {
        lock_rd(&self.mem).virtual_query(addr)
    }

    fn map_shared(
        &mut self,
        at: u64,
        pages: &std::sync::Arc<crate::SharedPages>,
        offset: u64,
        len: usize,
        protect: u32,
    ) -> Result<u64, CpuError> {
        lock_wr(&self.mem).map_shared(at, pages, offset, len, protect)
    }

    fn mem_map_image(
        &mut self,
        address: u64,
        size: usize,
        perms: RwxPerms,
    ) -> Result<(), CpuError> {
        lock_wr(&self.mem).map_image(address, size, perms)
    }

    fn register_region(&mut self, region: GuestRegion) {
        lock_wr(&self.mem).register_region(region);
    }

    fn find_region(&self, va: u64) -> Option<GuestRegion> {
        lock_rd(&self.mem).find_region(va).cloned()
    }

    fn cpu_stats(&self) -> Option<crate::CpuStats> {
        Some(crate::CpuStats {
            exec: crate::ExecStats {
                iced_insns: self.iced_steps,
            },
        })
    }

    fn mem_backend_name(&self) -> &'static str {
        lock_rd(&self.mem).backend_name()
    }

    fn install_runtime_hooks(
        &mut self,
        hook_begin: u64,
        hook_end: u64,
        stop_bitmap: std::sync::Arc<[u8]>,
    ) -> Result<(), CpuError> {
        let range_len = hook_end.saturating_sub(hook_begin).saturating_add(1);
        let expected_bytes = usize::try_from(range_len).unwrap_or(usize::MAX).div_ceil(8);
        if expected_bytes != usize::MAX && stop_bitmap.len() < expected_bytes {
            return Err(CpuError::Message(format!(
                "stop_bitmap too small: {} < {expected_bytes}",
                stop_bitmap.len()
            )));
        }
        self.hooks = Some(HookWindow {
            begin: hook_begin,
            end: hook_end,
            stop_bitmap,
        });
        Ok(())
    }

    fn install_stop_signal(&mut self, stop_signal: crate::StopSignal) {
        self.stop_signal = Some(stop_signal);
    }

    fn run_until_stop(
        &mut self,
        begin: u64,
        until: u64,
        _timeout: u64,
        count: usize,
        _hook_begin: u64,
        _hook_end: u64,
    ) -> Result<RunUntilHook, CpuError> {
        self.regs.rip = begin;
        let budget = if count == 0 { 100_000_000_usize } else { count };

        let mut executed = 0_usize;
        // Interrupt checkpoint (see `crate::StopSignal`): one counter compare
        // per instruction, one atomic load per `STOP_POLL_INSNS`.
        let mut poll_at = crate::STOP_POLL_INSNS;
        while executed < budget {
            if executed >= poll_at {
                poll_at = executed.saturating_add(crate::STOP_POLL_INSNS);
                if self
                    .stop_signal
                    .as_ref()
                    .is_some_and(crate::StopSignal::is_requested)
                {
                    break;
                }
            }
            if until != 0 && self.regs.rip == until {
                break;
            }

            let rip_before = self.regs.rip;
            debug_regs_dump(&self.regs);
            if executed.is_multiple_of(16) {
                self.push_rip_trace(rip_before);
            }
            let hook_ref = self.hooks.as_ref();
            let mem_guard = lock_rd(&self.mem);
            match exec::step(&mem_guard, &mut self.regs, hook_ref) {
                Ok(StepResult::Continue) => {
                    drop(mem_guard);
                    executed = executed.saturating_add(1);
                    self.iced_steps = self.iced_steps.saturating_add(1);
                }
                Ok(StepResult::HostStop { address, size }) => {
                    return Ok(RunUntilHook {
                        code: CodeHookOutcome {
                            hit: true,
                            address,
                            size,
                        },
                        invalid_memory: InvalidMemoryAccess {
                            hit: false,
                            exception_code: 0,
                            access_type: 0,
                            address: 0,
                            size: 0,
                            value: 0,
                        },
                    });
                }
                Ok(StepResult::InvalidMemory(inv)) => {
                    return Ok(RunUntilHook {
                        code: CodeHookOutcome {
                            hit: false,
                            address: 0,
                            size: 0,
                        },
                        invalid_memory: InvalidMemoryAccess {
                            hit: true,
                            exception_code: crate::exception_code::ACCESS_VIOLATION,
                            access_type: inv.access_type.as_i32(),
                            address: inv.address,
                            size: inv.size,
                            value: inv.value,
                        },
                    });
                }
                Ok(StepResult::Trap { exception_code }) => {
                    return Ok(RunUntilHook {
                        code: CodeHookOutcome {
                            hit: false,
                            address: 0,
                            size: 0,
                        },
                        invalid_memory: InvalidMemoryAccess {
                            hit: true,
                            exception_code,
                            access_type: 0,
                            address: self.regs.rip,
                            size: 0,
                            value: 0,
                        },
                    });
                }
                Err(CpuError::DivideByZero(rip)) => {
                    return Err(CpuError::DivideByZero(rip));
                }
                Err(e) => {
                    let trace = self.rip_trace_vec();
                    let trace_s = trace
                        .iter()
                        .map(|r| format!("{r:#x}"))
                        .collect::<Vec<_>>()
                        .join(" -> ");
                    let r = &self.regs;
                    return Err(CpuError::Message(format!(
                        "{e}; iced_regs rax={:#x} rbx={:#x} rcx={:#x} rdx={:#x} \
                         rsp={:#x} rbp={:#x} rsi={:#x} rdi={:#x} \
                         r8={:#x} r9={:#x} r12={:#x} r13={:#x} r14={:#x} r15={:#x}; \
                         iced_rip_trace=[{trace_s}]",
                        r.rax(),
                        r.rbx(),
                        r.rcx(),
                        r.rdx(),
                        r.rsp(),
                        r.rbp(),
                        r.rsi(),
                        r.rdi(),
                        r.r8(),
                        r.r9(),
                        r.gpr(12),
                        r.gpr(13),
                        r.gpr(14),
                        r.gpr(15),
                    )));
                }
            }
        }

        Ok(RunUntilHook {
            code: CodeHookOutcome {
                hit: false,
                address: 0,
                size: 0,
            },
            invalid_memory: InvalidMemoryAccess {
                hit: false,
                exception_code: 0,
                access_type: 0,
                address: 0,
                size: 0,
                value: 0,
            },
        })
    }

    fn return_from_win64_api(&mut self, rax: u64) -> Result<u64, CpuError> {
        let rsp = self.regs.rsp();
        let mut ret_bytes = [0_u8; 8];
        let mem_guard = lock_rd(&self.mem);
        mem_guard
            .read(rsp, &mut ret_bytes)
            .map_err(|e| CpuError::Message(format!("return_from_win64_api stack read: {e}")))?;
        drop(mem_guard);
        let return_address = u64::from_le_bytes(ret_bytes);
        self.regs.set_rsp(rsp.wrapping_add(8));
        self.regs.set_rax(rax);
        self.regs.rip = return_address;
        Ok(return_address)
    }

    fn read_rip(&mut self) -> Result<u64, CpuError> {
        Ok(self.regs.rip)
    }
    fn write_rip(&mut self, value: u64) -> Result<(), CpuError> {
        self.regs.rip = value;
        Ok(())
    }
    fn read_rsp(&mut self) -> Result<u64, CpuError> {
        Ok(self.regs.rsp())
    }
    fn write_rsp(&mut self, value: u64) -> Result<(), CpuError> {
        self.regs.set_rsp(value);
        Ok(())
    }
    fn read_rax(&mut self) -> Result<u64, CpuError> {
        Ok(self.regs.rax())
    }
    fn write_rax(&mut self, value: u64) -> Result<(), CpuError> {
        self.regs.set_rax(value);
        Ok(())
    }
    fn write_xmm0(&mut self, value: u64) -> Result<(), CpuError> {
        self.regs
            .write_xmm(iced_x86::Register::XMM0, u128::from(value))
    }
    fn read_rcx(&mut self) -> Result<u64, CpuError> {
        Ok(self.regs.rcx())
    }
    fn write_rcx(&mut self, value: u64) -> Result<(), CpuError> {
        self.regs.set_rcx(value);
        Ok(())
    }
    fn read_rdx(&mut self) -> Result<u64, CpuError> {
        Ok(self.regs.rdx())
    }
    fn write_rdx(&mut self, value: u64) -> Result<(), CpuError> {
        self.regs.set_rdx(value);
        Ok(())
    }
    fn read_r8(&mut self) -> Result<u64, CpuError> {
        Ok(self.regs.r8())
    }
    fn write_r8(&mut self, value: u64) -> Result<(), CpuError> {
        self.regs.set_r8(value);
        Ok(())
    }
    fn read_r9(&mut self) -> Result<u64, CpuError> {
        Ok(self.regs.r9())
    }
    fn write_r9(&mut self, value: u64) -> Result<(), CpuError> {
        self.regs.set_r9(value);
        Ok(())
    }
    fn read_rbx(&mut self) -> Result<u64, CpuError> {
        Ok(self.regs.gpr(3))
    }
    fn read_r12(&mut self) -> Result<u64, CpuError> {
        Ok(self.regs.gpr(12))
    }

    fn snapshot_thread_context(&mut self) -> crate::ThreadContext {
        self.regs.snapshot()
    }

    fn restore_thread_context(&mut self, ctx: &crate::ThreadContext) {
        self.regs.restore(ctx);
    }

    fn on_thread_switch(&mut self) {}

    fn set_gs_base(&mut self, base: u64) {
        self.regs.set_gs_base(base);
    }

    fn gs_base(&self) -> u64 {
        self.regs.gs_base()
    }
}
