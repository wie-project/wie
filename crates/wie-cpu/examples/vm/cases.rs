//! One x86 snippet per supported instruction form (assembled with GNU `as`).
//! `rsi` points at the data buffer and `rbx` is a small index. The third field
//! is the set of `NZCV` bits the instruction defines.

/// Host register the translator reads the segment base from, and the base the
/// harness binds it to: the case buffer, so an `fs:`/`gs:` case has memory at a
/// displacement it can reach.
pub(crate) const SEGMENT_REGISTER: u32 = 22;
pub(crate) const SEGMENT_BASE: u64 = crate::hv::DATA;
/// The translator's shadow-flags register: bit 0 odd parity, bit 1 `AF`, bit 2
/// `DF`.
pub(crate) const SHADOW_FLAGS: u32 = 20;
pub(crate) const ALL: u64 = 0xF000_0000;
/// Opt-in bit outside the `NZCV` field: compare `PF` and `AF` as well, read out
/// of the shadow-flags register. Logic ops leave `AF` undefined, so they must
/// not set it.
pub(crate) const PF_AF: u64 = 1 << 62;
/// Shifts by more than one leave OF undefined.
const NOT_OF: u64 = 0xE000_0000;
/// `btc` defines CF and keeps ZF.
const CF_ZF: u64 = 0x6000_0000;
/// `imul` defines CF and OF only.
const CF_OF: u64 = 0x3000_0000;

pub(crate) const CASES: &[(&str, &[u8], u64)] = &[
    ("add rax,rcx", &[0x48, 0x01, 0xc8], ALL | PF_AF),
    ("add eax,ecx", &[0x01, 0xc8], ALL | PF_AF),
    ("sub rax,rcx", &[0x48, 0x29, 0xc8], ALL | PF_AF),
    ("sub eax,ecx", &[0x29, 0xc8], ALL | PF_AF),
    ("cmp rax,rcx", &[0x48, 0x39, 0xc8], ALL | PF_AF),
    ("cmp eax,ecx", &[0x39, 0xc8], ALL | PF_AF),
    ("and rax,rcx", &[0x48, 0x21, 0xc8], ALL),
    ("or eax,ecx", &[0x09, 0xc8], ALL),
    ("xor rax,rcx", &[0x48, 0x31, 0xc8], ALL),
    ("xor edx,edx", &[0x31, 0xd2], ALL),
    ("test rax,rcx", &[0x48, 0x85, 0xc8], ALL),
    ("add rax,1", &[0x48, 0x83, 0xc0, 0x01], ALL | PF_AF),
    ("sub rax,-1", &[0x48, 0x83, 0xe8, 0xff], ALL | PF_AF),
    (
        "add eax,0x12345678",
        &[0x05, 0x78, 0x56, 0x34, 0x12],
        ALL | PF_AF,
    ),
    ("cmp rcx,1", &[0x48, 0x83, 0xf9, 0x01], ALL | PF_AF),
    // `inc`/`dec` keep CF and `not` keeps every flag, so `ALL` compares the
    // preserved bits against iced as well as the ones the op writes.
    ("inc rax", &[0x48, 0xff, 0xc0], ALL),
    ("inc eax", &[0xff, 0xc0], ALL),
    ("dec rcx", &[0x48, 0xff, 0xc9], ALL),
    ("inc qword [rsi]", &[0x48, 0xff, 0x06], ALL),
    ("dec dword [rsi+4]", &[0xff, 0x4e, 0x04], ALL),
    ("neg rax", &[0x48, 0xf7, 0xd8], ALL),
    ("neg eax", &[0xf7, 0xd8], ALL),
    ("neg qword [rsi]", &[0x48, 0xf7, 0x1e], ALL),
    ("not rax", &[0x48, 0xf7, 0xd0], ALL),
    ("not dword [rsi+4]", &[0xf7, 0x56, 0x04], ALL),
    // Carry-in is part of the operand, so these also assert the flag survives
    // the boundary in both directions.
    ("adc rax,rcx", &[0x48, 0x11, 0xc8], ALL | PF_AF),
    ("adc eax,ecx", &[0x11, 0xc8], ALL | PF_AF),
    ("sbb rax,rcx", &[0x48, 0x19, 0xc8], ALL | PF_AF),
    ("sbb eax,ecx", &[0x19, 0xc8], ALL | PF_AF),
    ("adc qword [rsi],rdx", &[0x48, 0x11, 0x16], ALL | PF_AF),
    ("sbb dword [rsi+4],ecx", &[0x19, 0x4e, 0x04], ALL | PF_AF),
    // `imul` defines only CF and OF; the rest are undefined, so they are not
    // compared.
    ("imul rax,rcx", &[0x48, 0x0f, 0xaf, 0xc1], CF_OF),
    // One-operand `mul` writes `rdx:rax`, so `rdx` is part of the result as well
    // as the source of `CF`/`OF`.
    ("mul ecx", &[0xf7, 0xe1], CF_OF),
    ("mul rcx", &[0x48, 0xf7, 0xe1], CF_OF),
    ("mul dword [rsi+4]", &[0xf7, 0x66, 0x04], CF_OF),
    ("mul qword [rsi+8]", &[0x48, 0xf7, 0x66, 0x08], CF_OF),
    ("mul eax", &[0xf7, 0xe0], CF_OF),
    ("mul rdx", &[0x48, 0xf7, 0xe2], CF_OF),
    // One-operand `imul`: signed, and `CF`/`OF` say the product did not fit.
    ("imul ecx", &[0xf7, 0xe9], CF_OF),
    ("imul rcx", &[0x48, 0xf7, 0xe9], CF_OF),
    ("imul dword [rsi+4]", &[0xf7, 0x6e, 0x04], CF_OF),
    ("imul qword [rsi]", &[0x48, 0xf7, 0x2e], CF_OF),
    // `div`/`idiv` define no flags at all, and the dividend is `rdx:rax` — the
    // harness sets those three up for these cases rather than randomising them,
    // including the rounds where x86 faults (zero divisor, quotient too wide).
    ("div ecx", &[0xf7, 0xf1], 0),
    ("idiv ecx", &[0xf7, 0xf9], 0),
    // The memory form: the divisor comes from the buffer, so it is whatever the
    // round put there — and iced is the authority on whether it faults.
    ("div dword [rsi+4]", &[0xf7, 0x66, 0x04], 0),
    // The 64-bit forms, whose dividend is the whole of `rdx:rax`. Translated:
    // `rdx` zero (`xor edx, edx`) or the sign extension of `rax` (`cqo`). A
    // genuine 128-bit dividend still falls back, so these cases stay in the two
    // shapes compiled code produces.
    ("div rcx", &[0x48, 0xf7, 0xf1], 0),
    ("idiv rcx", &[0x48, 0xf7, 0xf9], 0),
    ("idiv qword [rsi+8]", &[0x48, 0xf7, 0x7e, 0x08], 0),
    // `ret imm16`: the extra comes off `rsp` after the pop, and the case ends
    // in its own `ret`, so the stack pointer is part of the comparison.
    ("ret 8", &[0xc2, 0x08, 0x00], ALL),
    // `cvtsi2sd` keeps the upper half of the destination and rounds the way
    // MXCSR says; the 32- and 64-bit sources are different conversions.
    ("cvtsi2sd xmm1,ecx", &[0xf2, 0x0f, 0x2a, 0xc9], ALL),
    ("cvtsi2sd xmm1,rcx", &[0xf2, 0x48, 0x0f, 0x2a, 0xc9], ALL),
    ("cvtsi2sd xmm1,qword [rsi]", &[0xf2, 0x0f, 0x2a, 0x0e], ALL),
    (
        "cvtsi2sd xmm1,dword [rsi+4]",
        &[0xf2, 0x0f, 0x2a, 0x4e, 0x04],
        ALL,
    ),
    // `movlpd` loads the low lane and keeps the upper one, where `movsd` clears
    // it — the case compares the whole 128-bit destination, so both halves are
    // checked.
    ("movlpd xmm1,[rsi]", &[0x66, 0x0f, 0x12, 0x0e], ALL),
    ("movlpd [rsi],xmm1", &[0x66, 0x0f, 0x13, 0x0e], ALL),
    ("imul eax,ecx", &[0x0f, 0xaf, 0xc1], CF_OF),
    ("imul rax,rcx,7", &[0x48, 0x6b, 0xc1, 0x07], CF_OF),
    ("imul edx,dword [rsi],-3", &[0x6b, 0x16, 0xfd], CF_OF),
    ("imul rax,qword [rsi]", &[0x48, 0x0f, 0xaf, 0x06], CF_OF),
    // `cmpxchg` defines every arithmetic flag, from `rax - dst`.
    (
        "cmpxchg qword [rsi],rdx",
        &[0x48, 0x0f, 0xb1, 0x16],
        ALL | PF_AF,
    ),
    (
        "cmpxchg dword [rsi+4],ecx",
        &[0x0f, 0xb1, 0x4e, 0x04],
        ALL | PF_AF,
    ),
    ("cmpxchg rcx,rdx", &[0x48, 0x0f, 0xb1, 0xd1], ALL | PF_AF),
    ("cmpxchg r8d,r9d", &[0x45, 0x0f, 0xb1, 0xc8], ALL | PF_AF),
    // `fs:`/`gs:` operands are relative to the guest's TEB, which the harness
    // binds below `GS_BASE`.
    (
        "mov eax,gs:[0x68]",
        &[0x65, 0x8b, 0x04, 0x25, 0x68, 0x00, 0x00, 0x00],
        ALL,
    ),
    ("mov fs:[rbx+8],ecx", &[0x64, 0x89, 0x4b, 0x08], ALL),
    (
        "add rax,gs:[rbx*8+0x10]",
        &[0x65, 0x48, 0x03, 0x44, 0xdb, 0x10],
        ALL,
    ),
    (
        "mov gs:[0x30],rax",
        &[0x65, 0x48, 0x89, 0x04, 0x25, 0x30, 0x00, 0x00, 0x00],
        ALL,
    ),
    // The vector forms add the same base; `lea` ignores it.
    (
        "movups xmm1,gs:[rbx+16]",
        &[0x65, 0x0f, 0x10, 0x4b, 0x10],
        ALL,
    ),
    (
        "movups gs:[rbx+rbx*4+32],xmm1",
        &[0x65, 0x0f, 0x11, 0x4c, 0x9b, 0x20],
        ALL,
    ),
    (
        "movsd xmm2,gs:[0x28]",
        &[0x65, 0xf2, 0x0f, 0x10, 0x14, 0x25, 0x28, 0x00, 0x00, 0x00],
        ALL,
    ),
    (
        "movss gs:[rbx+4],xmm1",
        &[0x65, 0xf3, 0x0f, 0x11, 0x4b, 0x04],
        ALL,
    ),
    (
        "movlpd xmm1,fs:[rbx+8]",
        &[0x64, 0x66, 0x0f, 0x12, 0x4b, 0x08],
        ALL,
    ),
    (
        "paddd xmm1,gs:[0x20]",
        &[0x65, 0x66, 0x0f, 0xfe, 0x0c, 0x25, 0x20, 0x00, 0x00, 0x00],
        ALL,
    ),
    (
        "vmovups ymm3,gs:[rbx+0x20]",
        &[0x65, 0xc5, 0xfc, 0x10, 0x5b, 0x20],
        ALL,
    ),
    (
        "vpbroadcastb xmm3,gs:[rbx+5]",
        &[0x65, 0xc4, 0xe2, 0x79, 0x78, 0x5b, 0x05],
        ALL,
    ),
    ("lea rax,gs:[rbx+16]", &[0x65, 0x48, 0x8d, 0x43, 0x10], ALL),
    // Both outcomes: a random `edx:eax` never matches, a loaded one does.
    ("cmpxchg8b [rsi]", &[0x0f, 0xc7, 0x0e], ALL),
    (
        "lock cmpxchg8b [rsi+8]",
        &[0xf0, 0x0f, 0xc7, 0x4e, 0x08],
        ALL,
    ),
    (
        "mov eax,[rsi]; mov edx,[rsi+4]; cmpxchg8b [rsi]",
        &[0x8b, 0x06, 0x8b, 0x56, 0x04, 0x0f, 0xc7, 0x0e],
        ALL,
    ),
    // Rotates: CF is the last bit rotated out, OF only defined for a count of 1.
    ("rol rax,1", &[0x48, 0xd1, 0xc0], ALL),
    ("ror rax,1", &[0x48, 0xd1, 0xc8], ALL),
    ("rol eax,7", &[0xc1, 0xc0, 0x07], ALL),
    ("ror ecx,13", &[0xc1, 0xc9, 0x0d], ALL),
    ("rol rax,32", &[0x48, 0xc1, 0xc0, 0x20], ALL),
    ("rol rax,3", &[0x48, 0xc1, 0xc0, 0x03], NOT_OF),
    ("rol rdx,17", &[0x48, 0xc1, 0xc2, 0x11], NOT_OF),
    ("ror rax,3", &[0x48, 0xc1, 0xc8, 0x03], NOT_OF),
    ("rol rax,33", &[0x48, 0xc1, 0xc0, 0x21], NOT_OF),
    ("rol qword [rsi],3", &[0x48, 0xc1, 0x06, 0x03], NOT_OF),
    ("ror dword [rsi+4],5", &[0xc1, 0x4e, 0x04, 0x05], NOT_OF),
    // None of these write a flag, so `ALL` here asserts they are preserved.
    ("movsxd rax,ecx", &[0x48, 0x63, 0xc1], ALL),
    ("movsxd rax,[rsi]", &[0x48, 0x63, 0x06], ALL),
    ("movsx rax,cl", &[0x48, 0x0f, 0xbe, 0xc1], ALL),
    ("movsx eax,cl", &[0x0f, 0xbe, 0xc1], ALL),
    ("movsx edx,r8w", &[0x41, 0x0f, 0xbf, 0xd0], ALL),
    ("movsx rax,byte [rsi]", &[0x48, 0x0f, 0xbe, 0x06], ALL),
    // A 32-bit address size (`67h`): the sum wraps at 32 bits.
    ("lea edi,[ebx-8]", &[0x67, 0x8d, 0x7b, 0xf8], ALL),
    (
        "lea rax,[ecx+edx*4+0x10]",
        &[0x67, 0x48, 0x8d, 0x44, 0x91, 0x10],
        ALL,
    ),
    ("lea eax,[ecx+edx]", &[0x67, 0x8d, 0x04, 0x11], ALL),
    // `lock`ed read-modify-writes are one LSE instruction each: the flags come
    // from the old value it returns.
    ("lock add [rsi],rdx", &[0xf0, 0x48, 0x01, 0x16], ALL | PF_AF),
    (
        "lock add [rsi+4],ecx",
        &[0xf0, 0x01, 0x4e, 0x04],
        ALL | PF_AF,
    ),
    ("lock add byte [rsi],dl", &[0xf0, 0x00, 0x16], ALL | PF_AF),
    (
        "lock add word [rsi+2],cx",
        &[0xf0, 0x66, 0x01, 0x4e, 0x02],
        ALL | PF_AF,
    ),
    ("lock sub [rsi],rdx", &[0xf0, 0x48, 0x29, 0x16], ALL | PF_AF),
    (
        "lock sub dword [rsi+4],0x10",
        &[0xf0, 0x83, 0x6e, 0x04, 0x10],
        ALL | PF_AF,
    ),
    ("lock adc [rsi],rdx", &[0xf0, 0x48, 0x11, 0x16], ALL | PF_AF),
    (
        "lock sbb [rsi+4],ecx",
        &[0xf0, 0x19, 0x4e, 0x04],
        ALL | PF_AF,
    ),
    ("lock inc qword [rsi]", &[0xf0, 0x48, 0xff, 0x06], ALL),
    ("lock dec dword [rsi+4]", &[0xf0, 0xff, 0x4e, 0x04], ALL),
    ("lock inc byte [rsi+1]", &[0xf0, 0xfe, 0x46, 0x01], ALL),
    ("lock or [rsi],rdx", &[0xf0, 0x48, 0x09, 0x16], ALL),
    ("lock and [rsi+4],ecx", &[0xf0, 0x21, 0x4e, 0x04], ALL),
    (
        "lock xor [rsi+rbx*8],rdx",
        &[0xf0, 0x48, 0x31, 0x14, 0xde],
        ALL,
    ),
    (
        "lock and byte [rsi+1],0x7f",
        &[0xf0, 0x80, 0x66, 0x01, 0x7f],
        ALL,
    ),
    (
        "lock cmpxchg [rsi],rdx",
        &[0xf0, 0x48, 0x0f, 0xb1, 0x16],
        ALL | PF_AF,
    ),
    (
        "lock cmpxchg [rsi+4],ecx",
        &[0xf0, 0x0f, 0xb1, 0x4e, 0x04],
        ALL | PF_AF,
    ),
    ("xadd rax,rcx", &[0x48, 0x0f, 0xc1, 0xc8], ALL | PF_AF),
    ("xadd eax,ecx", &[0x0f, 0xc1, 0xc8], ALL | PF_AF),
    ("xadd eax,eax", &[0x0f, 0xc1, 0xc0], ALL | PF_AF),
    ("xadd [rsi],rdx", &[0x48, 0x0f, 0xc1, 0x16], ALL | PF_AF),
    (
        "lock xadd [rsi],rdx",
        &[0xf0, 0x48, 0x0f, 0xc1, 0x16],
        ALL | PF_AF,
    ),
    (
        "lock xadd [rsi+4],ecx",
        &[0xf0, 0x0f, 0xc1, 0x4e, 0x04],
        ALL | PF_AF,
    ),
    // None of these changes a register or a flag.
    ("pause", &[0xf3, 0x90], ALL),
    ("mfence", &[0x0f, 0xae, 0xf0], ALL),
    ("lfence", &[0x0f, 0xae, 0xe8], ALL),
    ("sfence", &[0x0f, 0xae, 0xf8], ALL),
    ("cdqe", &[0x48, 0x98], ALL),
    ("cwde", &[0x98], ALL),
    // The two that open a signed divide by writing the high half of the
    // dividend. `cwd` is deliberately absent: it writes `dx` alone, and the
    // 16-bit `idiv` it belongs to stays a fallback.
    ("cdq", &[0x99], ALL),
    ("cqo", &[0x48, 0x99], ALL),
    ("xchg rax,rcx", &[0x48, 0x91], ALL),
    ("xchg eax,ecx", &[0x91], ALL),
    ("xchg qword [rsi],rdx", &[0x48, 0x87, 0x16], ALL),
    ("xchg r8d,[rsi+4]", &[0x44, 0x87, 0x46, 0x04], ALL),
    ("and edx,1", &[0x83, 0xe2, 0x01], ALL),
    ("xor eax,0xdeadbeef", &[0x35, 0xef, 0xbe, 0xad, 0xde], ALL),
    ("cmp [rsi],rcx", &[0x48, 0x39, 0x0e], ALL | PF_AF),
    ("cmp rcx,[rsi]", &[0x48, 0x3b, 0x0e], ALL | PF_AF),
    ("add qword [rsi],1", &[0x48, 0x83, 0x06, 0x01], ALL | PF_AF),
    ("add [rsi+4],ecx", &[0x01, 0x4e, 0x04], ALL | PF_AF),
    ("xor [rsi+rbx*8],rdx", &[0x48, 0x31, 0x14, 0xde], ALL),
    ("add rax,[rsi+8]", &[0x48, 0x03, 0x46, 0x08], ALL | PF_AF),
    ("xor rax,[rsi]", &[0x48, 0x33, 0x06], ALL),
    ("mov rax,[rsi+rbx*8]", &[0x48, 0x8b, 0x04, 0xde], ALL),
    // Base, scaled index *and* a displacement: one `add` plus the access's own
    // register-offset form, where building the whole sum costs two.
    (
        "mov rax,[rsi+rbx*8+0x10]",
        &[0x48, 0x8b, 0x44, 0xde, 0x10],
        ALL,
    ),
    (
        "mov [rsi+rbx*8+0x18],rdx",
        &[0x48, 0x89, 0x54, 0xde, 0x18],
        ALL,
    ),
    (
        "mulsd xmm0,[rsi+rbx*8+0x10]",
        &[0xf2, 0x0f, 0x59, 0x44, 0xde, 0x10],
        ALL,
    ),
    ("mov eax,[rsi+rbx*4]", &[0x8b, 0x04, 0x9e], ALL),
    ("mov [rsi+rbx*8],rdx", &[0x48, 0x89, 0x14, 0xde], ALL),
    ("mov [rsi+rbx*4+0x10],edx", &[0x89, 0x54, 0x9e, 0x10], ALL),
    ("mov [rsi+rbx],r8b", &[0x44, 0x88, 0x04, 0x1e], ALL),
    ("mov [rsi+3],dx", &[0x66, 0x89, 0x56, 0x03], ALL),
    // Narrow destinations merge into the low bits of the register, so these
    // also assert the rest of the register survives: `mov al,[rsi]` must not
    // clear `ah` or the top of `rax`.
    ("mov al,[rsi]", &[0x8a, 0x06], ALL),
    ("mov dl,al", &[0x88, 0xc2], ALL),
    ("mov ax,[rsi+2]", &[0x66, 0x8b, 0x46, 0x02], ALL),
    ("mov al,0x7f", &[0xb0, 0x7f], ALL),
    ("mov cw,[rsi]", &[0x66, 0x8b, 0x0e], ALL),
    // Value-only `inc`/`dec`/`neg`/`not`: translated when nothing reads a flag,
    // and these cases leave the CPU at a boundary, so iced is the oracle for
    // the byte in memory either way.
    ("neg byte [rsi]", &[0xf6, 0x1e], ALL),
    ("inc byte [rsi+1]", &[0xfe, 0x46, 0x01], ALL),
    ("not byte [rsi+2]", &[0xf6, 0x56, 0x02], ALL),
    ("neg cl", &[0xf6, 0xd9], ALL),
    // 8- and 16-bit `add`/`sub`: the flags come from the narrow width, so the
    // carry out of bit 7/15 is what `CF` has to mean.
    ("add cx,r8w", &[0x66, 0x41, 0x03, 0xc8], ALL | PF_AF),
    // `bt`/`bts`/`btr`/`btc`: `CF` is the old bit, `ZF` is untouched.
    ("bts r8d,8", &[0x41, 0x0f, 0xba, 0xe8, 0x08], CF_ZF),
    ("btr eax,3", &[0x0f, 0xba, 0xf0, 0x03], CF_ZF),
    ("bt rax,40", &[0x48, 0x0f, 0xba, 0xe0, 0x28], CF_ZF),
    ("btc rdx,1", &[0x48, 0x0f, 0xba, 0xf2, 0x01], CF_ZF),
    ("add ax,0x1234", &[0x66, 0x05, 0x34, 0x12], ALL | PF_AF),
    (
        "add word [rsi+2],cx",
        &[0x66, 0x01, 0x4e, 0x02],
        ALL | PF_AF,
    ),
    (
        "sub word [rsi+4],0x10",
        &[0x66, 0x83, 0x6e, 0x04, 0x10],
        ALL | PF_AF,
    ),
    ("sub al,cl", &[0x2a, 0xc1], ALL | PF_AF),
    ("add dl,0x7f", &[0x80, 0xc2, 0x7f], ALL | PF_AF),
    ("add byte [rsi],dl", &[0x00, 0x16], ALL | PF_AF),
    ("sub r9b,r10b", &[0x45, 0x28, 0xd1], ALL | PF_AF),
    // A store whose displacement is too large to fold into the addressing mode:
    // the address is built through `IMM`, so the value must not live there.
    // 7za's `movl $1,0xf5b0(%rdi)` wrote the displacement until it did not.
    (
        "mov dword [rsi+0x1001],1",
        &[0xc7, 0x86, 0x01, 0x10, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00],
        ALL,
    ),
    (
        "mov byte [rsi+0x1001],0x41",
        &[0xc6, 0x86, 0x01, 0x10, 0x00, 0x00, 0x41],
        ALL,
    ),
    (
        "setb byte [rsi+0x1001]",
        &[0x0f, 0x92, 0x86, 0x01, 0x10, 0x00, 0x00],
        ALL,
    ),
    // The same forms with the flags *dead*: the `cmp` after them overwrites the
    // flags, so the narrow `add`/`sub` runs without the operands shifted to the
    // top of the word and its result must not be shifted back down. 7za's
    // number-to-string loop is this shape, and `rcx` lost its low byte to it.
    (
        "add cl,cl; cmp eax,ecx",
        &[0x02, 0xc9, 0x39, 0xc8],
        ALL | PF_AF,
    ),
    (
        "sub cl,r9b; cmp eax,ecx",
        &[0x44, 0x2a, 0xc9, 0x39, 0xc8],
        ALL | PF_AF,
    ),
    (
        "add cx,cx; cmp eax,ecx",
        &[0x66, 0x01, 0xc9, 0x39, 0xc8],
        ALL | PF_AF,
    ),
    // `MOV r/m64, imm32` sign-extends its 32-bit immediate. This is the shape
    // compilers use for a negative 64-bit constant.
    (
        "mov rcx,-0xa30",
        &[0x48, 0xc7, 0xc1, 0xd0, 0xf5, 0xff, 0xff],
        ALL,
    ),
    (
        "mov rdx,0x7fffffff",
        &[0x48, 0xc7, 0xc2, 0xff, 0xff, 0xff, 0x7f],
        ALL,
    ),
    (
        "mov qword [rsi+8],-2",
        &[0x48, 0xc7, 0x46, 0x08, 0xfe, 0xff, 0xff, 0xff],
        ALL,
    ),
    ("mov eax,0x80000001", &[0xb8, 0x01, 0x00, 0x00, 0x80], ALL),
    (
        "movabs rax,imm",
        &[0x48, 0xb8, 0x44, 0x7a, 0xbf, 0xcb, 0x8d, 0x40, 0x39, 0x01],
        ALL,
    ),
    (
        "mov rax,-1",
        &[0x48, 0xc7, 0xc0, 0xff, 0xff, 0xff, 0xff],
        ALL,
    ),
    ("mov r8d,r9d", &[0x45, 0x89, 0xc8], ALL),
    ("mov r8,r9", &[0x4d, 0x89, 0xc8], ALL),
    ("movzx edx,r8b", &[0x41, 0x0f, 0xb6, 0xd0], ALL),
    ("movzx eax,word [rsi+1]", &[0x0f, 0xb7, 0x46, 0x01], ALL),
    ("movzx ecx,byte [rsi+rbx]", &[0x0f, 0xb6, 0x0c, 0x1e], ALL),
    // High-byte sources: `ah` is bits 8..15 of the host register, so the
    // extraction is a bitfield move rather than a byte move.
    ("movzx ecx,ah", &[0x0f, 0xb6, 0xcc], ALL),
    ("movsx eax,ah", &[0x0f, 0xbe, 0xc4], ALL),
    ("movsx rax,bh", &[0x48, 0x0f, 0xbe, 0xc7], ALL),
    // Base, index and a 32-bit displacement: the shape 7za's decoder uses.
    (
        "movzx eax,byte [rsi+rbx+0x40]",
        &[0x0f, 0xb6, 0x84, 0x1e, 0x40, 0x00, 0x00, 0x00],
        ALL,
    ),
    (
        "movzx eax,word [rsi+rbx+0x40]",
        &[0x0f, 0xb7, 0x84, 0x1e, 0x40, 0x00, 0x00, 0x00],
        ALL,
    ),
    (
        "lea rax,[rax+rax*2+1]",
        &[0x48, 0x8d, 0x44, 0x40, 0x01],
        ALL,
    ),
    ("lea eax,[rcx+rdx*4-7]", &[0x8d, 0x44, 0x91, 0xf9], ALL),
    (
        "lea eax,[rdx*8-5]",
        &[0x8d, 0x04, 0xd5, 0xfb, 0xff, 0xff, 0xff],
        ALL,
    ),
    ("lea eax,[rcx-1]", &[0x8d, 0x41, 0xff], ALL),
    ("lea ecx,[rcx+rcx*2]", &[0x8d, 0x0c, 0x49], ALL),
    // A scale that is not the access's own: the displacement goes into the
    // access when it is a multiple of its size.
    ("mov eax,[rsi+rbx*8+16]", &[0x8b, 0x44, 0xde, 0x10], ALL),
    (
        "mov rax,[rsi+rbx*2+24]",
        &[0x48, 0x8b, 0x44, 0x5e, 0x18],
        ALL,
    ),
    (
        "mov rax,[rsi+rbx*2+19]",
        &[0x48, 0x8b, 0x44, 0x5e, 0x13],
        ALL,
    ),
    ("mov [rsi+rbx*2+8],ecx", &[0x89, 0x4c, 0x5e, 0x08], ALL),
    ("movups xmm1,[rsi+rbx]", &[0x0f, 0x10, 0x0c, 0x1e], ALL),
    ("movups [rsi+rbx],xmm1", &[0x0f, 0x11, 0x0c, 0x1e], ALL),
    (
        "movups xmm1,[rsi+rbx*4+16]",
        &[0x0f, 0x10, 0x4c, 0x9e, 0x10],
        ALL,
    ),
    (
        "movups [rsi+rbx*4+32],xmm1",
        &[0x0f, 0x11, 0x4c, 0x9e, 0x20],
        ALL,
    ),
    (
        "movss xmm1,[rsi+rbx*4]",
        &[0xf3, 0x0f, 0x10, 0x0c, 0x9e],
        ALL,
    ),
    ("movsd xmm1,[rsi+rbx]", &[0xf2, 0x0f, 0x10, 0x0c, 0x1e], ALL),
    (
        "movss [rsi+rbx*8+8],xmm1",
        &[0xf3, 0x0f, 0x11, 0x4c, 0xde, 0x08],
        ALL,
    ),
    (
        "pmovzxbq xmm1,[rsi+rbx]",
        &[0x66, 0x0f, 0x38, 0x32, 0x0c, 0x1e],
        ALL,
    ),
    (
        "lea rdx,[rcx*8+0x100000]",
        &[0x48, 0x8d, 0x14, 0xcd, 0x00, 0x00, 0x10, 0x00],
        ALL,
    ),
    (
        "lea rax,[rcx+rax*8+0x10000]",
        &[0x48, 0x8d, 0x84, 0xc1, 0x00, 0x00, 0x01, 0x00],
        ALL,
    ),
    (
        "lea rax,[rcx-0x10000]",
        &[0x48, 0x8d, 0x81, 0x00, 0x00, 0xff, 0xff],
        ALL,
    ),
    ("mov rax,[rsi-8]", &[0x48, 0x8b, 0x46, 0xf8], ALL),
    (
        "mov rax,[rsi+rbx*2+0x300]",
        &[0x48, 0x8b, 0x84, 0x5e, 0x00, 0x03, 0x00, 0x00],
        ALL,
    ),
    ("mov rax,[rsi+3]", &[0x48, 0x8b, 0x46, 0x03], ALL),
    (
        "push rax; push -5; pop rdx; pop r8",
        &[0x50, 0x6a, 0xfb, 0x5a, 0x41, 0x58],
        ALL,
    ),
    // call +1 (over the ret) into: `add rax,rcx; ret`
    (
        "call; ret",
        &[0xe8, 0x01, 0x00, 0x00, 0x00, 0xc3, 0x48, 0x01, 0xc8],
        ALL,
    ),
    ("shl rax,1", &[0x48, 0xd1, 0xe0], ALL),
    ("shl rax,0xd", &[0x48, 0xc1, 0xe0, 0x0d], NOT_OF),
    ("shl rax,0x3f", &[0x48, 0xc1, 0xe0, 0x3f], NOT_OF),
    ("shl eax,1", &[0xd1, 0xe0], ALL),
    ("shl eax,0x1f", &[0xc1, 0xe0, 0x1f], NOT_OF),
    ("shr rax,1", &[0x48, 0xd1, 0xe8], ALL),
    // By `cl`: the count is random every round, so a count of zero — which
    // must leave the value and every flag alone — is covered too.
    ("shl rax,cl", &[0x48, 0xd3, 0xe0], NOT_OF),
    ("shl eax,cl", &[0xd3, 0xe0], NOT_OF),
    ("shr rax,cl", &[0x48, 0xd3, 0xe8], NOT_OF),
    ("shr eax,cl", &[0xd3, 0xe8], NOT_OF),
    ("sar rax,cl", &[0x48, 0xd3, 0xf8], NOT_OF),
    ("sar eax,cl", &[0xd3, 0xf8], NOT_OF),
    ("shr rax,0x7", &[0x48, 0xc1, 0xe8, 0x07], NOT_OF),
    ("shr rax,0x3f", &[0x48, 0xc1, 0xe8, 0x3f], NOT_OF),
    ("shr eax,1", &[0xd1, 0xe8], ALL),
    ("shr eax,0x11", &[0xc1, 0xe8, 0x11], NOT_OF),
    ("sar rax,1", &[0x48, 0xd1, 0xf8], ALL),
    ("sar rax,0x3", &[0x48, 0xc1, 0xf8, 0x03], NOT_OF),
    ("sar eax,1", &[0xd1, 0xf8], ALL),
    ("sar eax,0x1f", &[0xc1, 0xf8, 0x1f], NOT_OF),
    ("shl eax,0x0", &[0xc1, 0xe0, 0x00], ALL),
    ("test dl,0x2", &[0xf6, 0xc2, 0x02], ALL),
    ("test cl,dl", &[0x84, 0xd1], ALL),
    ("cmp cl,dl", &[0x38, 0xd1], ALL | PF_AF),
    ("cmp BYTE [rsi],0x80", &[0x80, 0x3e, 0x80], ALL | PF_AF),
    ("cmp ax,cx", &[0x66, 0x39, 0xc8], ALL | PF_AF),
    (
        "cmp WORD [rsi+0x2],dx",
        &[0x66, 0x39, 0x56, 0x02],
        ALL | PF_AF,
    ),
    (
        "test WORD [rsi],0x8001",
        &[0x66, 0xf7, 0x06, 0x01, 0x80],
        ALL,
    ),
    ("btc rax,0x3f", &[0x48, 0x0f, 0xba, 0xf8, 0x3f], CF_ZF),
    ("btc eax,0x0", &[0x0f, 0xba, 0xf8, 0x00], CF_ZF),
    ("btc rdx,0x11", &[0x48, 0x0f, 0xba, 0xfa, 0x11], CF_ZF),
    ("cmovb rax,rcx", &[0x48, 0x0f, 0x42, 0xc1], ALL),
    ("cmovne rax,r8", &[0x49, 0x0f, 0x45, 0xc0], ALL),
    ("cmovg rax,QWORD [rsi]", &[0x48, 0x0f, 0x4f, 0x06], ALL),
    ("sete al", &[0x0f, 0x94, 0xc0], ALL),
    ("setl cl", &[0x0f, 0x9c, 0xc1], ALL),
    ("seta r8b", &[0x41, 0x0f, 0x97, 0xc0], ALL),
    ("setb BYTE [rsi+0x1]", &[0x0f, 0x92, 0x46, 0x01], ALL),
    (
        "movsd QWORD [rsi+0x10],xmm1",
        &[0xf2, 0x0f, 0x11, 0x4e, 0x10],
        ALL,
    ),
    ("movsd xmm0,xmm1", &[0xf2, 0x0f, 0x10, 0xc1], ALL),
    ("movapd xmm3,xmm2", &[0x66, 0x0f, 0x28, 0xda], ALL),
    ("movaps xmm0,XMMWORD [rsi]", &[0x0f, 0x28, 0x06], ALL),
    (
        "movups XMMWORD [rsi+0x3],xmm1",
        &[0x0f, 0x11, 0x4e, 0x03],
        ALL,
    ),
    ("pxor xmm3,xmm3", &[0x66, 0x0f, 0xef, 0xdb], ALL),
    ("xorps xmm0,xmm1", &[0x0f, 0x57, 0xc1], ALL),
    ("addsd xmm0,xmm1", &[0xf2, 0x0f, 0x58, 0xc1], ALL),
    ("subsd xmm0,xmm1", &[0xf2, 0x0f, 0x5c, 0xc1], ALL),
    ("mulsd xmm0,xmm1", &[0xf2, 0x0f, 0x59, 0xc1], ALL),
    ("divsd xmm0,xmm1", &[0xf2, 0x0f, 0x5e, 0xc1], ALL),
    (
        "addsd xmm2,QWORD [rsi+0x8]",
        &[0xf2, 0x0f, 0x58, 0x56, 0x08],
        ALL,
    ),
    (
        "mulsd xmm0,QWORD [rsi+rbx*8]",
        &[0xf2, 0x0f, 0x59, 0x04, 0xde],
        ALL,
    ),
    ("comisd xmm0,xmm1", &[0x66, 0x0f, 0x2f, 0xc1], ALL),
    ("ucomisd xmm2,QWORD [rsi]", &[0x66, 0x0f, 0x2e, 0x16], ALL),
    ("cvttsd2si rax,xmm0", &[0xf2, 0x48, 0x0f, 0x2c, 0xc0], ALL),
    ("cvttsd2si eax,xmm1", &[0xf2, 0x0f, 0x2c, 0xc1], ALL),
    ("cmovl eax,ecx", &[0x0f, 0x4c, 0xc1], ALL),
    ("cmovo eax,ecx", &[0x0f, 0x40, 0xc1], ALL),
    (
        "movsd xmm0,QWORD [rsi+0x8]",
        &[0xf2, 0x0f, 0x10, 0x46, 0x08],
        ALL,
    ),
    // The `movd`/`movq`/`movss`/`movhps` family: each writes a different part
    // of its destination, so which half survives is the point.
    ("movss xmm0,xmm1", &[0xf3, 0x0f, 0x10, 0xc1], ALL),
    ("movss xmm0,[rsi+8]", &[0xf3, 0x0f, 0x10, 0x46, 0x08], ALL),
    ("movss [rsi+8],xmm1", &[0xf3, 0x0f, 0x11, 0x4e, 0x08], ALL),
    ("movd xmm0,ecx", &[0x66, 0x0f, 0x6e, 0xc1], ALL),
    ("movd ecx,xmm1", &[0x66, 0x0f, 0x7e, 0xc9], ALL),
    ("movd xmm0,[rsi+4]", &[0x66, 0x0f, 0x6e, 0x46, 0x04], ALL),
    ("movd [rsi+4],xmm1", &[0x66, 0x0f, 0x7e, 0x4e, 0x04], ALL),
    ("movq xmm0,rcx", &[0x66, 0x48, 0x0f, 0x6e, 0xc1], ALL),
    ("movq rcx,xmm1", &[0x66, 0x48, 0x0f, 0x7e, 0xc9], ALL),
    ("movq xmm0,[rsi+8]", &[0xf3, 0x0f, 0x7e, 0x46, 0x08], ALL),
    ("movq [rsi+8],xmm1", &[0x66, 0x0f, 0xd6, 0x4e, 0x08], ALL),
    ("movq xmm0,xmm1", &[0xf3, 0x0f, 0x7e, 0xc1], ALL),
    ("movhps xmm0,[rsi+8]", &[0x0f, 0x16, 0x46, 0x08], ALL),
    ("movhps [rsi+8],xmm1", &[0x0f, 0x17, 0x4e, 0x08], ALL),
    // The packed-integer ops a real guest actually runs, each one instruction
    // of lowering: bitwise, per-lane subtract, interleave (`zip1`/`zip2`),
    // compare, the byte pack, and the immediate shifts with their two edge
    // counts.
    ("pand xmm0,xmm1", &[0x66, 0x0f, 0xdb, 0xc1], ALL),
    ("pandn xmm0,xmm1", &[0x66, 0x0f, 0xdf, 0xc1], ALL),
    ("por xmm0,xmm1", &[0x66, 0x0f, 0xeb, 0xc1], ALL),
    ("psubb xmm0,xmm1", &[0x66, 0x0f, 0xf8, 0xc1], ALL),
    ("psubw xmm0,xmm1", &[0x66, 0x0f, 0xf9, 0xc1], ALL),
    ("psubd xmm0,xmm1", &[0x66, 0x0f, 0xfa, 0xc1], ALL),
    ("psubq xmm0,xmm1", &[0x66, 0x0f, 0xfb, 0xc1], ALL),
    ("punpcklbw xmm0,xmm1", &[0x66, 0x0f, 0x60, 0xc1], ALL),
    ("punpcklwd xmm0,xmm1", &[0x66, 0x0f, 0x61, 0xc1], ALL),
    ("punpckldq xmm0,xmm1", &[0x66, 0x0f, 0x62, 0xc1], ALL),
    ("punpcklqdq xmm0,xmm1", &[0x66, 0x0f, 0x6c, 0xc1], ALL),
    ("punpckhbw xmm0,xmm1", &[0x66, 0x0f, 0x68, 0xc1], ALL),
    ("punpckhwd xmm0,xmm1", &[0x66, 0x0f, 0x69, 0xc1], ALL),
    ("punpckhdq xmm0,xmm1", &[0x66, 0x0f, 0x6a, 0xc1], ALL),
    ("punpckhqdq xmm0,xmm1", &[0x66, 0x0f, 0x6d, 0xc1], ALL),
    ("pcmpeqb xmm0,xmm1", &[0x66, 0x0f, 0x74, 0xc1], ALL),
    ("pcmpeqw xmm0,xmm1", &[0x66, 0x0f, 0x75, 0xc1], ALL),
    ("pcmpeqd xmm0,xmm1", &[0x66, 0x0f, 0x76, 0xc1], ALL),
    ("packuswb xmm0,xmm1", &[0x66, 0x0f, 0x67, 0xc1], ALL),
    ("psllw xmm0,5", &[0x66, 0x0f, 0x71, 0xf0, 0x05], ALL),
    ("pslld xmm0,5", &[0x66, 0x0f, 0x72, 0xf0, 0x05], ALL),
    ("psllq xmm0,7", &[0x66, 0x0f, 0x73, 0xf0, 0x07], ALL),
    ("psrlw xmm0,3", &[0x66, 0x0f, 0x71, 0xd0, 0x03], ALL),
    ("psrld xmm0,5", &[0x66, 0x0f, 0x72, 0xd0, 0x05], ALL),
    ("psrlq xmm0,7", &[0x66, 0x0f, 0x73, 0xd0, 0x07], ALL),
    ("psraw xmm0,3", &[0x66, 0x0f, 0x71, 0xe0, 0x03], ALL),
    ("psrad xmm0,5", &[0x66, 0x0f, 0x72, 0xe0, 0x05], ALL),
    // Counts at or past the lane width: clears, or the sign in every bit.
    ("psllw xmm0,16", &[0x66, 0x0f, 0x71, 0xf0, 0x10], ALL),
    ("psrlw xmm0,20", &[0x66, 0x0f, 0x71, 0xd0, 0x14], ALL),
    ("psrad xmm0,40", &[0x66, 0x0f, 0x72, 0xe0, 0x28], ALL),
    // The count in an `xmm`: one broadcast count for every lane, clamped to
    // the lane width, negated for the right shifts.
    ("psllw xmm0,xmm1", &[0x66, 0x0f, 0xf1, 0xc1], ALL),
    ("psrlw xmm0,xmm1", &[0x66, 0x0f, 0xd1, 0xc1], ALL),
    ("psraw xmm0,xmm1", &[0x66, 0x0f, 0xe1, 0xc1], ALL),
    ("pslld xmm0,xmm1", &[0x66, 0x0f, 0xf2, 0xc1], ALL),
    ("psrld xmm0,xmm1", &[0x66, 0x0f, 0xd2, 0xc1], ALL),
    ("psrad xmm0,xmm1", &[0x66, 0x0f, 0xe2, 0xc1], ALL),
    ("psllq xmm0,xmm1", &[0x66, 0x0f, 0xf3, 0xc1], ALL),
    ("psrlq xmm0,xmm1", &[0x66, 0x0f, 0xd3, 0xc1], ALL),
    ("psrad xmm3,xmm1", &[0x66, 0x0f, 0xe2, 0xd9], ALL),
    // `pshufd` is a `tbl` over a byte-index vector built from the immediate.
    (
        "pshufd xmm0,xmm1,0x1b",
        &[0x66, 0x0f, 0x70, 0xc1, 0x1b],
        ALL,
    ),
    (
        "pshufd xmm2,xmm3,0xb1",
        &[0x66, 0x0f, 0x70, 0xd3, 0xb1],
        ALL,
    ),
    (
        "pshufd xmm4,xmm5,0xe4",
        &[0x66, 0x0f, 0x70, 0xe5, 0xe4],
        ALL,
    ),
    (
        "pshufd xmm4,xmm5,0x00",
        &[0x66, 0x0f, 0x70, 0xe5, 0x00],
        ALL,
    ),
    (
        "pshufd xmm0,[rsi],0x39",
        &[0x66, 0x0f, 0x70, 0x06, 0x39],
        ALL,
    ),
    ("cvtsi2ss xmm0,ecx", &[0xf3, 0x0f, 0x2a, 0xc1], ALL),
    ("cvtsi2ss xmm0,[rsi]", &[0xf3, 0x0f, 0x2a, 0x06], ALL),
    // Truncation has to keep x86's integer-indefinite result out of range.
    ("cvttss2si eax,xmm1", &[0xf3, 0x0f, 0x2c, 0xc1], ALL),
    ("cvttss2si rax,xmm1", &[0xf3, 0x48, 0x0f, 0x2c, 0xc1], ALL),
    ("divss xmm0,xmm1", &[0xf3, 0x0f, 0x5e, 0xc1], ALL),
    ("divss xmm2,[rsi+8]", &[0xf3, 0x0f, 0x5e, 0x56, 0x08], ALL),
    // 8- and 16-bit logic: the result merges into the low byte or word, and the
    // flags come from it rather than from the full register.
    ("and dl,al", &[0x20, 0xc2], ALL),
    ("or dl,al", &[0x08, 0xc2], ALL),
    ("xor cl,dl", &[0x30, 0xd1], ALL),
    ("and al,cl", &[0x20, 0xc8], ALL),
    ("or r8b,cl", &[0x41, 0x20, 0xc8], ALL),
    ("xor ax,cx", &[0x66, 0x31, 0xc8], ALL),
    ("or dl,BYTE [rsi+3]", &[0x0a, 0x56, 0x03], ALL),
    ("and BYTE [rsi+1],0x7f", &[0x80, 0x66, 0x01, 0x7f], ALL),
    ("or BYTE [rsi+2],dl", &[0x08, 0x56, 0x02], ALL),
    ("or WORD [rsi+6],cx", &[0x66, 0x09, 0x4e, 0x06], ALL),
    (
        "and WORD [rsi+4],0x0f0f",
        &[0x66, 0x81, 0x66, 0x04, 0x0f, 0x0f],
        ALL,
    ),
    (
        "mov WORD [rsi+8],0x1234",
        &[0x66, 0xc7, 0x46, 0x08, 0x34, 0x12],
        ALL,
    ),
    // 8- and 16-bit shifts: the count is not masked to the register width, and
    // only the narrow part of the destination is written back.
    ("shr BYTE [rsi+1],1", &[0xd0, 0x6e, 0x01], ALL),
    ("shr BYTE [rsi+1],3", &[0xc0, 0x6e, 0x01, 0x03], NOT_OF),
    ("shr BYTE [rsi+5],4", &[0xc0, 0x6e, 0x05, 0x04], NOT_OF),
    ("sar BYTE [rsi+2],1", &[0xd0, 0x7e, 0x02], ALL),
    ("shl WORD [rsi+4],1", &[0x66, 0xd1, 0x66, 0x04], ALL),
    (
        "sar WORD [rsi+6],2",
        &[0x66, 0xc1, 0x7e, 0x06, 0x02],
        NOT_OF,
    ),
    ("shl BYTE [rsi+7],2", &[0xc0, 0x66, 0x07, 0x02], NOT_OF),
    ("shr dl,1", &[0xd0, 0xea], ALL),
    ("sar ax,1", &[0x66, 0xd1, 0xf8], ALL),
    ("shl cl,3", &[0xc0, 0xe1, 0x03], NOT_OF),
    // String ops: the translator runs `rep` as an inline loop, so the count,
    // the direction flag and the buffer contents are all compared, not just
    // the registers. `rep` also has an empty count, which does nothing.
    ("rep movsb", &[0xf3, 0xa4], ALL),
    ("rep movsw", &[0x66, 0xf3, 0xa5], ALL),
    ("rep movsq", &[0xf3, 0x48, 0xa5], ALL),
    ("rep stosb", &[0xf3, 0xaa], ALL),
    ("rep stosw", &[0x66, 0xf3, 0xab], ALL),
    ("rep stosq", &[0xf3, 0x48, 0xab], ALL),
    // Backwards, with `DF` set by the guest itself.
    ("std; rep movsb", &[0xfd, 0xf3, 0xa4], ALL),
    ("std; rep stosq", &[0xfd, 0xf3, 0x48, 0xab], ALL),
    // Without `rep`: one element, and no loop.
    ("movsb", &[0xa4], ALL),
    ("stosb", &[0xaa], ALL),
];
