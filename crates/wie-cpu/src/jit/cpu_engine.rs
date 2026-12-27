//! `CpuEngine` trait implementation for `JitCpu` (host-call interface).
//!
//! As a submodule it may `impl crate::CpuEngine for super::JitCpu`; the impl
//! accesses `JitCpu`'s pipeline methods via their `pub(super)` bumps.

#![allow(
    unsafe_code, // Cranelift finalized fn pointers + host mem helpers
    private_interfaces // JitShared/PerThreadJitState expose crate-private types
)]

use super::fast_api::JitFastPathConfig;
use super::pipeline::CompiledRunMeta;
use super::{CacheEntry, JitCpu};
use crate::exec::{HookWindow, StepResult};
use crate::lock::{read_unpoisoned, write_unpoisoned};
use crate::{CodeHookOutcome, CpuEngine, CpuError, InvalidMemoryAccess, RunUntilHook, RwxPerms};
use std::sync::atomic::Ordering;

impl CpuEngine for JitCpu {
    fn mem_map(&mut self, address: u64, size: usize, perms: RwxPerms) -> Result<(), CpuError> {
        let mut mem = write_unpoisoned(&self.shared.mem);
        let r = mem.map(address, size, perms);
        self.shared
            .mem_gen
            .store(mem.generation(), Ordering::Release);
        r
    }

    fn mem_write(&mut self, address: u64, bytes: &[u8]) -> Result<(), CpuError> {
        write_unpoisoned(&self.shared.mem).write(address, bytes)?;
        self.note_code_write(address, bytes.len());
        self.drain_pending_code_writes();
        Ok(())
    }

    fn mem_read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), CpuError> {
        read_unpoisoned(&self.shared.mem).read(address, bytes)
    }

    fn host_span(&mut self, address: u64, len: usize, write: bool) -> Option<*mut u8> {
        read_unpoisoned(&self.shared.mem).host_span(address, len, write)
    }

    fn host_slice(&self, address: u64, len: usize) -> Option<&[u8]> {
        if len == 0 {
            return Some(&[]);
        }
        let ptr = read_unpoisoned(&self.shared.mem).host_span(address, len, false)?;
        // SAFETY: as `IcedCpu::host_slice` — the mmap arena outlives the read
        // guard, and the `&self` borrow excludes concurrent unmapping.
        #[expect(unsafe_code)]
        Some(unsafe { std::slice::from_raw_parts(ptr, len) })
    }

    fn host_slice_mut(&self, address: u64, len: usize) -> Option<&mut [u8]> {
        if len == 0 {
            return Some(&mut []);
        }
        let ptr = read_unpoisoned(&self.shared.mem).host_span(address, len, true)?;
        // SAFETY: as `IcedCpu::host_slice_mut` — `host_span(.., write=true)`
        // denies executable spans, so SMC invalidation is never required for
        // a returned slice.
        #[expect(unsafe_code)]
        Some(unsafe { std::slice::from_raw_parts_mut(ptr, len) })
    }

    fn mem_copy(&mut self, dst: u64, src: u64, len: usize) -> bool {
        read_unpoisoned(&self.shared.mem).mem_copy(dst, src, len)
    }

    fn mem_fill(&mut self, address: u64, byte: u8, len: usize) -> bool {
        read_unpoisoned(&self.shared.mem).mem_fill(address, byte, len)
    }

    fn mem_generation(&self) -> u64 {
        read_unpoisoned(&self.shared.mem).generation()
    }

    fn virtual_alloc(
        &mut self,
        addr: u64,
        size: usize,
        alloc_type: u32,
        protect: u32,
    ) -> Result<u64, CpuError> {
        let r = write_unpoisoned(&self.shared.mem).virtual_alloc(addr, size, alloc_type, protect);
        self.shared.mem_gen.store(
            read_unpoisoned(&self.shared.mem).generation(),
            Ordering::Release,
        );
        self.invalidate_tlb();
        r
    }

    fn virtual_free(&mut self, addr: u64, size: usize, free_type: u32) -> Result<(), CpuError> {
        let inv_span = self.code_inv_span_for_free(addr, size, free_type);
        self.invalidate_tlb();
        let r = write_unpoisoned(&self.shared.mem).virtual_free(addr, size, free_type);
        self.shared.mem_gen.store(
            read_unpoisoned(&self.shared.mem).generation(),
            Ordering::Release,
        );
        if r.is_ok()
            && let Some((a, n)) = inv_span
        {
            self.invalidate_code_range(a, n);
        }
        r
    }

    fn virtual_protect(
        &mut self,
        addr: u64,
        size: usize,
        new_protect: u32,
    ) -> Result<u32, CpuError> {
        let r = write_unpoisoned(&self.shared.mem).virtual_protect(addr, size, new_protect);
        self.shared.mem_gen.store(
            read_unpoisoned(&self.shared.mem).generation(),
            Ordering::Release,
        );
        // X-loss: dropping execute permission invalidates any compiled blocks
        // over the range. An unparseable protect is treated as non-executable,
        // matching the previous `allows_execute(u32)`, which returned false for
        // values outside the supported set.
        let loses_exec = crate::mem::protect::PageProtect::from_win32(new_protect)
            .is_none_or(|p| !p.allows_execute());
        if r.is_ok() && loses_exec {
            self.invalidate_code_range(addr, size);
        }
        self.invalidate_tlb();
        r
    }

    fn virtual_query(&self, addr: u64) -> crate::MemoryBasicInformation {
        read_unpoisoned(&self.shared.mem).virtual_query(addr)
    }

    fn flush_instruction_cache(&mut self, addr: u64, size: usize) -> Result<(), CpuError> {
        if size == 0 {
            if !self.shared.cache.pin().is_empty() {
                self.clear_compiled();
                self.invalidate_chain_and_shadow();
                self.stats.exec.code_invs = self.stats.exec.code_invs.saturating_add(1);
            }
        } else {
            self.invalidate_code_range(addr, size);
        }
        Ok(())
    }

    fn mem_map_image(
        &mut self,
        address: u64,
        size: usize,
        perms: RwxPerms,
    ) -> Result<(), CpuError> {
        let r = write_unpoisoned(&self.shared.mem).map_image(address, size, perms);
        self.shared.mem_gen.store(
            read_unpoisoned(&self.shared.mem).generation(),
            Ordering::Release,
        );
        self.invalidate_tlb();
        r
    }

    fn cpu_stats(&self) -> Option<crate::JitStats> {
        Some(self.stats())
    }

    fn mem_backend_name(&self) -> &'static str {
        read_unpoisoned(&self.shared.mem).backend_name()
    }

    fn register_region(&mut self, region: crate::mem::GuestRegion) {
        write_unpoisoned(&self.shared.mem).register_region(region);
    }

    fn find_region(&self, va: u64) -> Option<crate::mem::GuestRegion> {
        read_unpoisoned(&self.shared.mem).find_region(va).cloned()
    }

    fn install_runtime_hooks(
        &mut self,
        hook_begin: u64,
        hook_end: u64,
        stop_bitmap: std::sync::Arc<[u8]>,
    ) -> Result<(), CpuError> {
        // Init-time clear before guest execution: preserve the persistent
        // ledger (see `clear_compiled_keep_ledger`).
        self.clear_compiled_keep_ledger();
        self.invalidate_tlb();
        self.invalidate_chain_and_shadow();
        let range_len = hook_end.saturating_sub(hook_begin).saturating_add(1);
        let expected_bytes = usize::try_from(range_len).unwrap_or(usize::MAX).div_ceil(8);
        if expected_bytes != usize::MAX && stop_bitmap.len() < expected_bytes {
            return Err(CpuError::Message(format!(
                "stop_bitmap too small: {} < {expected_bytes}",
                stop_bitmap.len()
            )));
        }
        self.thread.hooks = Some(HookWindow {
            begin: hook_begin,
            end: hook_end,
            stop_bitmap,
        });
        Ok(())
    }

    fn install_stop_signal(&mut self, stop_signal: crate::StopSignal) {
        self.stop_signal = Some(stop_signal);
    }

    fn configure_jit_fast_path(&mut self, cfg: JitFastPathConfig) {
        self.configure_fast_path(cfg);
        self.invalidate_chain_and_shadow();
    }

    fn precompile_at(&mut self, address: u64) {
        if !self.shared.engine_ready.load(Ordering::Relaxed) {
            return;
        }
        if let Some(hook) = self.thread.hooks.as_ref()
            && hook.should_host_stop(address)
        {
            return;
        }
        // Offer the code cache the block before compiling it.
        //
        // This is the one block whose compile is entirely on the critical path —
        // it runs before the guest does, so nothing overlaps it — and it was the
        // one block the cache was never asked about: `try_compile` does not probe
        // (`pipeline/mod.rs`), and the dispatcher cannot make up for it, because the
        // `insert_ready` below installs this address `Ready` and a `Ready` entry
        // never reaches the miss path where `restore_or_probe` lives. Measured on
        // `crt_hello`: the blob for the entry VA was written on run 1 and restored
        // never, while a second block in the same guest restored from run 2 on —
        // so the zero was a missing call site, not an empty cache.
        //
        // `restore_or_probe` installs what it replays, so returning here is the
        // whole action: the guest's first dispatch finds it `Ready`. It is also
        // the ledger's probe (a metadata hit returns `restored == false`), which
        // costs one byte-hash of this block and changes nothing the compile path
        // does.
        {
            let mem = read_unpoisoned(&self.shared.mem);
            if let Some(probe) = self.shared.restore_or_probe(&mem, address)
                && probe.restored
            {
                return;
            }
        }
        if let Some(compiled) = self.try_compile(address) {
            self.insert_ready(address, compiled);
        } else {
            self.shared
                .cache
                .pin()
                .get_or_insert(address, CacheEntry::Never);
            // Mirror mark_never's negative-ledger recording.
            self.shared.persist_record_never(address);
        }
    }

    fn precompile_deferred_at(&mut self, address: u64) {
        if !self.shared.engine_ready.load(Ordering::Relaxed) {
            return;
        }
        if let Some(hook) = self.thread.hooks.as_ref()
            && hook.should_host_stop(address)
        {
            return;
        }
        // Decode once here, then hand the block to the background compiler so
        // session init does not block on Cranelift. The guest cannot reach the
        // stub until it starts executing, so the compile overlaps with the
        // entry-point run; the miss path waits (bounded) if it is not done.
        // Bake-before-decode: snapshot the invalidation generation first (see
        // `step_one`) so prewarmed blocks can't bake a newer gen over
        // pre-invalidation bytes.
        let inv_gen = self.shared.invalidate_gen.load(Ordering::Acquire);
        let kind = {
            let mem = read_unpoisoned(&self.shared.mem);
            super::block::decode_pure_gpr_block(&mem, self.thread.hooks.as_ref(), address)
        };
        // Normal lane: nobody waits on this job — the compile overlaps with
        // session init and the miss path waits (bounded) only if the guest
        // reaches the block before it lands. Urgent jobs (guest-thread
        // promotions) jump ahead of these.
        match self.enqueue_bg(address, &kind, inv_gen, false) {
            super::shared::BgEnqueueOutcome::Queued(_) | super::shared::BgEnqueueOutcome::Ready => {
            }
            super::shared::BgEnqueueOutcome::Unavailable => {
                // Worker absent or queue full: compile inline (same fallback
                // the hot miss path uses) so the stub is still prewarmed.
                self.precompile_at(address);
            }
        }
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
        self.thread.regs.rip = begin;
        let budget = if count == 0 { 100_000_000_usize } else { count };
        let mut executed = 0_usize;
        // Interrupt checkpoint: the runtime's stop request is read once per
        // `STOP_POLL_INSNS` retired instructions, never per block, so ending a
        // long quantum early (a process exit waiting for this thread to leave
        // guest code) costs the hot path one counter compare.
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
            let rip = self.thread.regs.rip;
            if until != 0 && rip == until {
                break;
            }
            if let Some(hook) = self.thread.hooks.as_ref()
                && hook.should_host_stop(rip)
            {
                return Ok(RunUntilHook {
                    code: CodeHookOutcome {
                        hit: true,
                        address: rip,
                        size: 1,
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
            // Pick up background-installed Ready blocks into this thread's
            // chain table (cheap relaxed load; resync only after an install).
            // Acquire: pairs with the Release bumps — observing the bump makes
            // the preceding cache drops visible, so the resync's pin() below
            // cannot re-link entries from a pre-drop snapshot.
            let inv_gen = self.shared.invalidate_gen.load(Ordering::Acquire);
            if inv_gen != self.seen_invalidate_gen {
                // Another thread invalidated compiled code: our thread-local
                // chain table AND edge IC may map dropped VAs to stale fn
                // pointers. Purge them locally so the forced full resync
                // below cannot leave stale entries linked.
                self.seen_invalidate_gen = inv_gen;
                self.invalidate_chain_and_shadow();
            }
            let epoch = self.shared.cache_epoch.load(Ordering::Relaxed);
            if epoch != self.chain_sync_epoch {
                self.resync_chain_table(epoch);
            }
            // Hot chain: run consecutive Ready blocks without re-entering step_one.
            let mut chain_result = None;
            if self.shared.engine_ready.load(Ordering::Relaxed) {
                let meta = {
                    let cache = self.shared.cache.pin();
                    cache.get(&rip).and_then(|e| match e {
                        CacheEntry::Ready(c) => Some(CompiledRunMeta::from(c)),
                        _ => None,
                    })
                };
                if let Some(meta) = meta {
                    self.stats.exec.cache_hits = self.stats.exec.cache_hits.saturating_add(1);
                    let (result, retired) = self.finish_compiled(rip, meta);
                    match result {
                        StepResult::Continue => {
                            executed = executed.saturating_add(retired.max(1));
                            continue;
                        }
                        other => {
                            chain_result = Some(other);
                        }
                    }
                }
            }
            if let Some(result) = chain_result {
                return match result {
                    StepResult::HostStop { address, size } => Ok(RunUntilHook {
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
                    }),
                    StepResult::InvalidMemory(inv) => Ok(RunUntilHook {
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
                    }),
                    StepResult::Trap { exception_code } => Ok(RunUntilHook {
                        code: CodeHookOutcome {
                            hit: false,
                            address: 0,
                            size: 0,
                        },
                        invalid_memory: InvalidMemoryAccess {
                            hit: true,
                            exception_code,
                            access_type: 0,
                            address: self.thread.regs.rip,
                            size: 0,
                            value: 0,
                        },
                    }),
                    StepResult::Continue => Err(CpuError::Message(
                        "unexpected Continue from chained block RET".into(),
                    )),
                };
            }
            let (result, retired) = self.step_one()?;
            match result {
                StepResult::Continue => {
                    executed = executed.saturating_add(retired.max(1));
                }
                StepResult::HostStop { address, size } => {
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
                StepResult::InvalidMemory(inv) => {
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
                StepResult::Trap { exception_code } => {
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
                            address: self.thread.regs.rip,
                            size: 0,
                            value: 0,
                        },
                    });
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
        let rsp = self.thread.regs.rsp();
        let mut ret_bytes = [0_u8; 8];
        read_unpoisoned(&self.shared.mem)
            .read(rsp, &mut ret_bytes)
            .map_err(|e| CpuError::Message(format!("return_from_win64_api stack read: {e}")))?;
        let return_address = u64::from_le_bytes(ret_bytes);
        self.thread.regs.set_rsp(rsp.wrapping_add(8));
        self.thread.regs.set_rax(rax);
        self.thread.regs.rip = return_address;
        Ok(return_address)
    }

    fn read_rip(&mut self) -> Result<u64, CpuError> {
        Ok(self.thread.regs.rip)
    }
    fn write_rip(&mut self, value: u64) -> Result<(), CpuError> {
        self.thread.regs.rip = value;
        Ok(())
    }
    fn read_rsp(&mut self) -> Result<u64, CpuError> {
        Ok(self.thread.regs.rsp())
    }
    fn write_rsp(&mut self, value: u64) -> Result<(), CpuError> {
        self.thread.regs.set_rsp(value);
        Ok(())
    }
    fn read_rax(&mut self) -> Result<u64, CpuError> {
        Ok(self.thread.regs.rax())
    }
    fn write_rax(&mut self, value: u64) -> Result<(), CpuError> {
        self.thread.regs.set_rax(value);
        Ok(())
    }
    fn write_xmm0(&mut self, value: u64) -> Result<(), CpuError> {
        self.thread
            .regs
            .write_xmm(iced_x86::Register::XMM0, u128::from(value))
    }
    fn read_rcx(&mut self) -> Result<u64, CpuError> {
        Ok(self.thread.regs.rcx())
    }
    fn write_rcx(&mut self, value: u64) -> Result<(), CpuError> {
        self.thread.regs.set_rcx(value);
        Ok(())
    }
    fn read_rdx(&mut self) -> Result<u64, CpuError> {
        Ok(self.thread.regs.rdx())
    }
    fn write_rdx(&mut self, value: u64) -> Result<(), CpuError> {
        self.thread.regs.set_rdx(value);
        Ok(())
    }
    fn read_r8(&mut self) -> Result<u64, CpuError> {
        Ok(self.thread.regs.r8())
    }
    fn write_r8(&mut self, value: u64) -> Result<(), CpuError> {
        self.thread.regs.set_r8(value);
        Ok(())
    }
    fn read_r9(&mut self) -> Result<u64, CpuError> {
        Ok(self.thread.regs.r9())
    }
    fn write_r9(&mut self, value: u64) -> Result<(), CpuError> {
        self.thread.regs.set_r9(value);
        Ok(())
    }
    fn read_rbx(&mut self) -> Result<u64, CpuError> {
        Ok(self.thread.regs.gpr(3))
    }
    fn read_r12(&mut self) -> Result<u64, CpuError> {
        Ok(self.thread.regs.gpr(12))
    }

    fn snapshot_thread_context(&mut self) -> crate::ThreadContext {
        self.thread.regs.snapshot()
    }

    fn restore_thread_context(&mut self, ctx: &crate::ThreadContext) {
        self.thread.regs.restore(ctx);
    }

    fn on_thread_switch(&mut self) {
        self.invalidate_tlb();
        self.invalidate_chain_and_shadow();
    }

    fn set_gs_base(&mut self, base: u64) {
        self.thread.regs.set_gs_base(base);
    }

    fn gs_base(&self) -> u64 {
        self.thread.regs.gs_base()
    }
}
