//! Plan §3 gates 2 and 4: a real PE at its preferred base with per-page
//! protections, and a fault taken and handled inside the VM.
//!
//! Gate 2 — "map a PE image at its preferred base, set two adjacent 4 KiB pages
//! to different protections, and take the fault". The image is written through
//! the host mapping, then every 4 KiB page gets the permission its section asks
//! for, so a pair straddling a section boundary is split page by page.
//!
//! Gate 4 — "a fault handled by an EL1 vector inside the VM, timed". The
//! synchronous vector entry (offset `0x200`, EL1 with `SP_EL1`) is replaced by
//! a handler that reads `FAR_EL1`/`ESR_EL1`, steps `ELR_EL1` past the faulting
//! store and returns with `eret`: no VM exit, which is what guard pages and
//! self-modifying-code detection need. The same store loop is then timed
//! against a writable page, so the difference is one fault.
//!
//! The PE reader is deliberately small (base, size, section table): the
//! production loader is `wie-pe`'s, below `wie-runtime`, and `wie-cpu` has no
//! edge to it.
//!
//! The image lives in a [`GuestMemory`] — an [`IcedCpu`]'s — and
//! [`Mirror`] projects those pages into the VM's stage 1 with their rights. So
//! this command is also the check that the two runtimes share one memory
//! authority: the guest stores at EL1, and the interpreter reads the value
//! back out of the same page.

use std::sync::Arc;
use std::time::Instant;

use wie_cpu::vm::{Exit, Mirror, Registers, Vm};
use wie_cpu::{CpuEngine, GuestMemory, IcedCpu, RwxPerms};

const PAGE: u64 = 0x1000;
/// Where the probe's own AArch64 code goes. `pe` translates nothing, so the
/// code cache is free.
/// The probe code goes into the vCPU's own code cache, past word 0 (which the
/// assemble/copy test uses), so it cannot collide with the vector areas.
const LOOP_WORD: usize = 0x400;
/// The synchronous vector entry taken from EL1h.
const VECTOR_SYNC: u64 = 0x200;
/// The synchronous entry a fault is taken through: from the same EL at EL1,
/// from a *lower* EL at EL0.
fn vector_sync() -> u64 {
    if wie_cpu::a64::el0_guest() {
        0x400
    } else {
        VECTOR_SYNC
    }
}
/// The handler logs `FAR_EL1` and `ESR_EL1` here. A `GuestMemory` page, like
/// the image: the vector writes it and the host reads it back through the
/// interpreter's memory handle.
const LOG: u64 = 0x2_0000;
/// Fault-loop iterations: long enough that the timer's resolution is noise.
const FAULTS: u64 = 1 << 16;

/// `mrs x9, esr_el1; ubfx x10, x9, #26, #6; cmp x10, #0x15; b.ne 1f; hvc #0;
/// b .; 1: mrs x9, far_el1; mrs x10, esr_el1; sttr x9, [x11]; sttr x10,
/// [x11, #8]; mrs x12, elr_el1; add x12, x12, #4; msr elr_el1, x12; eret`,
/// assembled from `clang --target=arm64`. It clobbers `x9`, `x10` and `x12`,
/// which the probe's own guest code does not use.
///
/// The log stores are `sttr`, not `str`: an exception taken from EL0 sets
/// `PSTATE.PAN` on entry to EL1 (`SCTLR_EL1.SPAN`), so a privileged store to the
/// guest page this logs into faults. Any EL1 handler that touches guest memory
/// has to clear `PAN` or use the unprivileged form.
///
/// The first four words are the dispatch a real EL1 handler needs here: the
/// guest's exit is a trap, and at EL0 that trap arrives at this same entry, so
/// `EC` 0x15 (`SVC`) is relayed to the host as `hvc #0` and everything else is a
/// fault to skip past.
const HANDLER: [u32; 14] = [
    0xd538_5209,
    0xd35a_7d2a,
    0xf100_555f,
    0x5400_0061,
    0xd400_0002,
    0x1400_0000,
    0xd538_6009,
    0xd538_520a,
    0xf800_0969,
    0xf800_896a,
    0xd538_402c,
    0x9100_118c,
    0xd518_402c,
    0xd69f_03e0,
];

/// `str x1, [x0]; subs x2, x2, #1; b.ne -2; <exit #0>`: `x2` stores to the page
/// in `x0`. The last word is the trap the guest runs under — `hvc` at EL1,
/// `svc` at EL0.
fn loop_words() -> [u32; 4] {
    [0xf900_0001, 0xf100_0442, 0x54ff_ffc1, wie_cpu::a64::trap(0)]
}

/// Resolve a section name: 8 characters inline, or `/N` into the COFF string
/// table that follows the symbol table.
fn section_name(bytes: &[u8], at: usize, coff: usize) -> String {
    let raw = bytes.get(at..at + 8).unwrap_or(&[]);
    let inline: Vec<u8> = raw.iter().copied().take_while(|&b| b != 0).collect();
    if inline.first() != Some(&b'/') {
        return String::from_utf8_lossy(&inline).into_owned();
    }
    let offset = std::str::from_utf8(&inline[1..])
        .ok()
        .and_then(|digits| digits.parse::<usize>().ok())
        .unwrap_or(0);
    let symptoms = usize::try_from(u32_at(bytes, coff + 8).unwrap_or(0)).unwrap_or(0);
    let symbols = usize::try_from(u32_at(bytes, coff + 12).unwrap_or(0)).unwrap_or(0);
    let from = symptoms + symbols * 18 + offset;
    let rest = bytes.get(from..).unwrap_or(&[]);
    let name: Vec<u8> = rest.iter().copied().take_while(|&b| b != 0).collect();
    String::from_utf8_lossy(&name).into_owned()
}

/// `IMAGE_SCN_MEM_WRITE`.
const MEM_WRITE: u32 = 0x8000_0000;
/// `IMAGE_SCN_MEM_EXECUTE`.
const MEM_EXECUTE: u32 = 0x2000_0000;

pub(crate) struct Section {
    pub(crate) name: String,
    pub(crate) va: u64,
    /// `VirtualSize`: the bytes the section holds.
    size: u64,
    /// `VirtualSize` rounded up to a page: the pages it claims.
    span: u64,
    writable: bool,
    executable: bool,
    /// `(file offset, length)` of its raw data.
    pub(crate) raw: (usize, usize),
}

impl Section {
    fn protection(&self) -> &'static str {
        match (self.writable, self.executable) {
            (true, true) => "RWX",
            (true, false) => "RW",
            (false, true) => "R-X",
            (false, false) => "R--",
        }
    }

    fn covers(&self, va: u64) -> bool {
        (self.va..self.va + self.span).contains(&va)
    }
}

pub(crate) struct Pe {
    base: u64,
    /// `SizeOfImage`, rounded up to a page.
    span: u64,
    /// `SizeOfHeaders` bytes, read-only pages.
    headers: usize,
    pub(crate) sections: Vec<Section>,
}

fn u16_at(bytes: &[u8], at: usize) -> Result<u16, String> {
    let raw = bytes
        .get(at..at + 2)
        .ok_or_else(|| format!("truncated at {at:#x}"))?;
    Ok(u16::from_le_bytes([raw[0], raw[1]]))
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, String> {
    let raw = bytes
        .get(at..at + 4)
        .ok_or_else(|| format!("truncated at {at:#x}"))?;
    Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

fn u64_at(bytes: &[u8], at: usize) -> Result<u64, String> {
    let raw = bytes
        .get(at..at + 8)
        .ok_or_else(|| format!("truncated at {at:#x}"))?;
    Ok(u64::from_le_bytes(raw.try_into().unwrap_or([0; 8])))
}

fn page_down(at: u64) -> u64 {
    at & !(PAGE - 1)
}

fn page_up(at: u64) -> u64 {
    page_down(at + PAGE - 1)
}

impl Pe {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, String> {
        let pe = usize::try_from(u32_at(bytes, 0x3c)?).map_err(|_| "e_lfanew")?;
        if bytes.get(pe..pe + 4) != Some(b"PE\0\0") {
            return Err("no PE signature".into());
        }
        let coff = pe + 4;
        let count = usize::from(u16_at(bytes, coff + 2)?);
        let optional_header_size = usize::from(u16_at(bytes, coff + 16)?);
        let optional = coff + 20;
        if u16_at(bytes, optional)? != 0x20b {
            return Err("not PE32+".into());
        }
        let base = u64_at(bytes, optional + 24)?;
        let image_size = u64::from(u32_at(bytes, optional + 56)?);
        let headers =
            usize::try_from(u32_at(bytes, optional + 60)?).map_err(|_| "SizeOfHeaders")?;
        let table = optional
            .checked_add(optional_header_size)
            .ok_or("optional header size")?;
        let mut sections = Vec::new();
        for index in 0..count {
            let at = table + index * 40;
            if bytes.get(at..at + 40).is_none() {
                return Err("truncated section table".into());
            }
            let name = section_name(bytes, at, coff);
            let virtual_size = u64::from(u32_at(bytes, at + 8)?);
            let raw_size = u32_at(bytes, at + 16)?;
            let raw_at = u32_at(bytes, at + 20)?;
            let characteristics = u32_at(bytes, at + 36)?;
            let size = if virtual_size == 0 {
                u64::from(raw_size)
            } else {
                virtual_size
            };
            sections.push(Section {
                name,
                va: base + u64::from(u32_at(bytes, at + 12)?),
                size,
                span: page_up(size),
                writable: characteristics & MEM_WRITE != 0,
                executable: characteristics & MEM_EXECUTE != 0,
                raw: (raw_at as usize, raw_size as usize),
            });
        }
        Ok(Self {
            base,
            span: page_up(image_size),
            headers,
            sections,
        })
    }

    /// Whether the page holding `va` is writable: true when any writable
    /// section claims it. Header and unclaimed pages are read-only.
    fn page_writable(&self, va: u64) -> bool {
        self.sections
            .iter()
            .any(|section| section.writable && section.covers(va))
    }
}

/// Load `path` at its preferred base with its own page protections, then run
/// the two gates.
pub(crate) fn run(mut vm: Vm, path: &str) -> Result<(), String> {
    // The memory authority: an iced interpreter's guest memory. `mirror`
    // projects it into the VM's stage 1, so the guest and the interpreter read
    // and write the same bytes.
    let mut cpu = IcedCpu::open_x86_64();
    let mem = Arc::clone(cpu.guest_mem_arc());
    let mut mirror = Mirror::new();
    let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let pe = Pe::parse(&bytes)?;
    if !pe.base.is_multiple_of(PAGE) || pe.span == 0 {
        return Err("image base is not page aligned, or SizeOfImage is zero".into());
    }
    println!(
        "{path}\n  image base {:#x}, SizeOfImage {:#x} ({} pages), headers {} bytes",
        pe.base,
        pe.span,
        pe.span / PAGE,
        pe.headers
    );
    for section in &pe.sections {
        println!(
            "  {:<9} {:#011x}..{:#011x} {:>3} {}",
            section.name,
            section.va,
            section.va + section.span,
            section.protection(),
            if section.writable {
                "writable"
            } else {
                "read-only"
            }
        );
    }

    // Writable while it is filled, then protected page by page. Writing first
    // and protecting afterwards is what a loader does, and it is the only
    // order that works: the pages lose their write permission in the second
    // half.
    map(&mut cpu, pe.base, pe.span, RwxPerms::ALL)?;
    map(&mut cpu, LOG, PAGE, RwxPerms::ALL)?;
    let headers = bytes
        .get(..pe.headers)
        .ok_or("headers past the end of the file")?;
    write(&mut cpu, pe.base, headers)?;
    for section in &pe.sections {
        let (from, raw) = section.raw;
        let len = usize::try_from((raw as u64).min(section.size)).unwrap_or(0);
        if len == 0 {
            continue;
        }
        let data = bytes
            .get(from..from + len)
            .ok_or_else(|| format!("{}: raw data past the end of the file", section.name))?;
        write(&mut cpu, section.va, data)?;
    }
    let mut writable = 0;
    for va in (pe.base..pe.base + pe.span).step_by(PAGE as usize) {
        let page_writable = pe.page_writable(va);
        writable += usize::from(page_writable);
        let perms = if page_writable {
            RwxPerms::READ_WRITE
        } else {
            RwxPerms::READ
        };
        map(&mut cpu, va, PAGE, perms)?;
    }
    println!(
        "  mapped {} pages: {writable} writable, {} read-only",
        pe.span / PAGE,
        pe.span / PAGE - writable as u64
    );
    sync(&mut vm, &mut mirror, &mem, pe.base, pe.span)?;
    sync(&mut vm, &mut mirror, &mem, LOG, PAGE)?;

    let (writable, read_only) = adjacent_pair(&mut cpu, &mut vm, &mut mirror, &mem, &pe)?;
    take_fault(&mut vm, &mut cpu, writable, read_only)?;
    retry_after_flush(&mut vm, &mut cpu, &mut mirror, &mem)?;
    time_fault(&mut vm, &mut cpu, writable, read_only)?;
    churn(&mut vm, &mut cpu, &mut mirror, &mem)?;
    println!(
        "  {} guest pages in stage 1, shared with the interpreter",
        mirror.mapped_pages()
    );
    Ok(())
}

fn map(cpu: &mut IcedCpu, va: u64, len: u64, perms: RwxPerms) -> Result<(), String> {
    let len = usize::try_from(len).map_err(|_| "len does not fit usize".to_string())?;
    cpu.mem_map(va, len, perms).map_err(|e| e.to_string())
}

fn write(cpu: &mut IcedCpu, va: u64, bytes: &[u8]) -> Result<(), String> {
    cpu.mem_write(va, bytes).map_err(|e| e.to_string())
}

fn sync(
    vm: &mut Vm,
    mirror: &mut Mirror,
    mem: &Arc<std::sync::RwLock<GuestMemory>>,
    va: u64,
    len: u64,
) -> Result<(), String> {
    let guest = mem
        .read()
        .map_err(|_| "guest memory lock poisoned".to_string())?;
    mirror.map(vm, &guest, va, len)
}

/// A fault whose handling flushes the TLB, then runs the store again. The
/// address is in `x16`, as the translator forms it, and the flush stub uses
/// `x16` too: it has to put it back.
fn retry_after_flush(
    vm: &mut Vm,
    cpu: &mut IcedCpu,
    mirror: &mut Mirror,
    mem: &Arc<std::sync::RwLock<GuestMemory>>,
) -> Result<(), String> {
    const AT: u64 = 0x3_0000_0000;
    // `add x16, x0, #0; str x1, [x16]; <exit #0>`
    vm.write_code(
        vm.code_offset(LOOP_WORD),
        &[0x9100_0010, 0xf900_0201, wie_cpu::a64::trap(0)],
    );
    // Stage 1 holds the page read-only while the guest has made it writable
    // again: what a peer's `VirtualProtect` leaves behind for a moment.
    map(cpu, AT, PAGE, RwxPerms::READ)?;
    sync(vm, mirror, mem, AT, PAGE)?;
    map(cpu, AT, PAGE, RwxPerms::READ_WRITE)?;
    let regs = Registers {
        gpr: [AT, 0x77, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        ..Registers::default()
    };
    vm.enter(vm.code_address(LOOP_WORD), &regs)?;
    let Exit::Fault { far, .. } = vm.resume()? else {
        return Err("the store to a page mapped read-only did not fault".into());
    };
    let allowed = {
        let guest = mem
            .read()
            .map_err(|_| "guest memory lock poisoned".to_string())?;
        mirror.fault_in(vm, &guest, far, true)?
    };
    if matches!(allowed, wie_cpu::vm::mirror::Fault::Refused) {
        return Err(format!("fault_in refused the store to {far:#x}"));
    }
    vm.retry_fault()?;
    let exit = vm.resume()?;
    let mut stored = [0_u8; 8];
    cpu.mem_read(AT, &mut stored).map_err(|e| e.to_string())?;
    if !matches!(exit, Exit::Call(0, _)) || stored != 0x77_u64.to_le_bytes() {
        return Err(format!(
            "the retried store did not land at {AT:#x}: read {stored:02x?}"
        ));
    }
    // The gates after this one run the loop `take_fault` left there.
    vm.write_code(vm.code_offset(LOOP_WORD), &loop_words());
    println!("  a store retried after a TLB flush landed where it was aimed");
    Ok(())
}

/// Allocate, store through stage 1, release, many times over. `mmap` hands the
/// released arena's host address straight back, and a mirror that knew arenas by
/// address would send the next store into the dead one.
fn churn(
    vm: &mut Vm,
    cpu: &mut IcedCpu,
    mirror: &mut Mirror,
    mem: &Arc<std::sync::RwLock<GuestMemory>>,
) -> Result<(), String> {
    const AT: u64 = 0x2_0000_0000;
    const LEN: u64 = 0x10_0000;
    const MEM_RELEASE: u32 = 0x8000;
    const ROUNDS: u64 = 64;
    vm.write_code(vm.code_offset(LOOP_WORD), &loop_words());
    for round in 1..=ROUNDS {
        map(cpu, AT, LEN, RwxPerms::READ_WRITE)?;
        sync(vm, mirror, mem, AT, PAGE)?;
        let regs = Registers {
            gpr: [AT, round, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            ..Registers::default()
        };
        vm.enter(vm.code_address(LOOP_WORD), &regs)?;
        if !matches!(vm.resume()?, Exit::Call(0, _)) {
            return Err(format!("round {round}: the store did not complete"));
        }
        let mut stored = [0_u8; 8];
        cpu.mem_read(AT, &mut stored).map_err(|e| e.to_string())?;
        if stored != round.to_le_bytes() {
            return Err(format!(
                "round {round}: the store went to a released arena, read {stored:02x?}"
            ));
        }
        cpu.virtual_free(AT, 0, MEM_RELEASE)
            .map_err(|e| e.to_string())?;
        sync(vm, mirror, mem, AT, LEN)?;
    }
    println!("  {ROUNDS} rounds of allocate, store, release: every store landed");
    Ok(())
}

/// The adjacent page pair gate 2 needs: inside the image when a writable
/// section ends where a read-only one begins, else the two pages past the
/// image, split by hand.
fn adjacent_pair(
    cpu: &mut IcedCpu,
    vm: &mut Vm,
    mirror: &mut Mirror,
    mem: &Arc<std::sync::RwLock<GuestMemory>>,
    pe: &Pe,
) -> Result<(u64, u64), String> {
    let inside = (pe.base..pe.base + pe.span)
        .step_by(PAGE as usize)
        .find(|&va| pe.page_writable(va) != pe.page_writable(va + PAGE));
    if let Some(va) = inside {
        let (writable, read_only) = if pe.page_writable(va) {
            (va, va + PAGE)
        } else {
            (va + PAGE, va)
        };
        println!(
            "  adjacent pages from the image: {writable:#x} writable, \
             {read_only:#x} read-only"
        );
        return Ok((writable, read_only));
    }
    let at = page_up(pe.base + pe.span);
    map(cpu, at, 2 * PAGE, RwxPerms::ALL)?;
    map(cpu, at + PAGE, PAGE, RwxPerms::READ)?;
    sync(vm, mirror, mem, at, 2 * PAGE)?;
    println!(
        "  adjacent pages past the image: {at:#x} writable, {:#x} read-only",
        at + PAGE
    );
    Ok((at, at + PAGE))
}

/// Run one store to each page from EL1. The writable one lands; the read-only
/// one takes a data abort, which the default vector entry hands to the host.
fn take_fault(vm: &mut Vm, cpu: &mut IcedCpu, writable: u64, read_only: u64) -> Result<(), String> {
    vm.write_code(vm.code_offset(LOOP_WORD), &loop_words());
    for (page, faulting) in [(writable, false), (read_only, true)] {
        let regs = Registers {
            gpr: [page, 0x5a5a, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            ..Registers::default()
        };
        vm.enter(vm.code_address(LOOP_WORD), &regs)?;
        match (vm.resume()?, faulting) {
            (Exit::Call(0, _), false) => {
                // The store went through stage 1; the interpreter reads the
                // same page out of `GuestMemory`.
                let mut stored = [0_u8; 8];
                cpu.mem_read(page, &mut stored)
                    .map_err(|e| format!("reading the store back: {e}"))?;
                if stored != 0x5a5a_u64.to_le_bytes() {
                    return Err(format!("store to {page:#x} did not land: {stored:02x?}"));
                }
                println!(
                    "  store {page:#x}: ok, read back {:#x} through the interpreter",
                    0x5a5a
                );
            }
            (Exit::Fault { syndrome, pc, far }, true) => {
                // Data abort from the same EL, write, permission fault at
                // level 3 — the shape a guard page or an SMC check produces.
                let (ec, wnr, dfsc) = (syndrome >> 26, (syndrome >> 6) & 1, syndrome & 0x3f);
                // 0x25 is "data abort from the same EL", 0x24 "from a lower EL":
                // which one it is depends on where the guest runs, not on what
                // the store did.
                if far != page || !matches!(ec, 0x24 | 0x25) || wnr != 1 || dfsc != 0x0f {
                    return Err(format!(
                        "store {page:#x}: expected a write permission fault there, got \
                         esr {syndrome:#x} (ec {ec:#x}, wnr {wnr}, dfsc {dfsc:#x}) \
                         elr {pc:#x} far {far:#x}"
                    ));
                }
                println!(
                    "  store {page:#x}: fault, esr {syndrome:#x} (data abort, write, \
                     permission, level 3), far {far:#x}"
                );
            }
            (other, _) => {
                return Err(format!("store {page:#x}: {}", describe(&other)));
            }
        }
    }
    Ok(())
}

/// Gate 4: the same fault handled by an EL1 vector, and timed against the same
/// loop on a writable page.
fn time_fault(vm: &mut Vm, cpu: &mut IcedCpu, writable: u64, read_only: u64) -> Result<(), String> {
    // The handler replaces the stub at the synchronous entry for EL1h, so the
    // fault never reaches the host.
    // The log is a guest page. At EL0 it is user-accessible and `sttr` is what
    // gets past `PSTATE.PAN`; with the guest at EL1 it is EL1-only, where an
    // `sttr` is refused and the handler would fault into itself for ever.
    let mut handler = HANDLER;
    if !wie_cpu::a64::el0_guest() {
        for word in &mut handler {
            *word = match *word {
                0xf800_0969 => 0xf900_0169, // str x9, [x11]
                0xf800_896a => 0xf900_056a, // str x10, [x11, #8]
                other => other,
            };
        }
    }
    vm.write_code(vector_sync(), &handler);
    let mut timings = Vec::new();
    for (page, faults) in [(writable, false), (read_only, true)] {
        let regs = Registers {
            gpr: [
                page, 0x5a5a, FAULTS, 0, 0, 0, 0, 0, 0, 0, 0, LOG, 0, 0, 0, 0,
            ],
            ..Registers::default()
        };
        let started = Instant::now();
        vm.enter(vm.code_address(LOOP_WORD), &regs)?;
        match vm.resume()? {
            Exit::Call(0, _) => {}
            other => return Err(format!("fault loop on {page:#x}: {}", describe(&other))),
        }
        let ns = started.elapsed().as_secs_f64() * 1e9;
        println!(
            "  {FAULTS} stores to {page:#x}: {:.2} ms, {:.1} ns each{}",
            ns / 1e6,
            ns / FAULTS as f64,
            if faults { " (every one a fault)" } else { "" }
        );
        timings.push(ns);
    }
    let per_fault = (timings[1] - timings[0]) / FAULTS as f64;
    println!(
        "  fault handled inside the VM: {per_fault:.1} ns \
         (against {:.1} ns for the store it replaced)",
        timings[0] / FAULTS as f64
    );
    // The handler's own record, so the timing cannot be of the wrong page.
    let mut logged = [0_u8; 16];
    cpu.mem_read(LOG, &mut logged)
        .map_err(|e| format!("reading the vector's log: {e}"))?;
    let far = u64::from_le_bytes(logged[..8].try_into().unwrap_or([0; 8]));
    let esr = u64::from_le_bytes(logged[8..].try_into().unwrap_or([0; 8]));
    if far != read_only || !matches!(esr >> 26, 0x24 | 0x25) {
        return Err(format!(
            "the vector logged far {far:#x} esr {esr:#x}, not the read-only page"
        ));
    }
    println!("  last fault the vector saw: far {far:#x}, esr {esr:#x}");
    Ok(())
}

fn describe(exit: &Exit) -> String {
    match exit {
        Exit::Call(code, x16) => format!("unexpected exit {code} with x16 {x16:#x}"),
        Exit::Fault { syndrome, pc, far } => {
            format!("unexpected fault: esr {syndrome:#x} elr {pc:#x} far {far:#x}")
        }
        Exit::Slice => "unexpected slice".into(),
        Exit::Kicked => "unexpected kick".into(),
    }
}
