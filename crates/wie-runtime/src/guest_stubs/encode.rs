use super::config::GuestStubConfig;
use super::kind::FastPath;
use crate::asm_utils::patch_rel8;

/// Encoding context for the guest-stub machine-code bodies.
///
/// Receiver policy: the encoders share the [`GuestStubConfig`] VA table and
/// the output buffer they append to, so they live as methods on a
/// [`StubCtx`] instead of free functions that each thread `buf`/`config`
/// through their signatures. The config carries the callee VAs the bodies
/// embed (modal-loop callees, FLS table, cwd blob); genuinely per-call VAs
/// (the resolved `CreateDialogParamA/W` choice) stay as method parameters.
pub(crate) struct StubCtx<'a> {
    buf: &'a mut Vec<u8>,
    config: &'a GuestStubConfig,
}

impl<'a> StubCtx<'a> {
    /// Creates a context that appends encoded bytes into `buf` with the VA
    /// config in scope.
    pub(crate) fn new(buf: &'a mut Vec<u8>, config: &'a GuestStubConfig) -> Self {
        Self { buf, config }
    }

    /// Shared `GetMessageA` → `IsDialogMessageA` → `DispatchMessageA` modal-loop
    /// body, appended to the context's buffer after a prologue that stored the
    /// dialog HWND in `[rsp+0x20]` and set up the 0x60-byte stack frame.
    ///
    /// ```text
    /// .loop:
    ///   lea rcx, [rsp+0x28]      ; lpMsg
    ///   xor edx, edx             ; hWnd = NULL — real modal loops pull every
    ///                            ; thread message (the owner's WM_TIMER must
    ///                            ; still be dispatched inside the dialog)
    ///   xor r8d, r8d; xor r9d, r9d
    ///   call GetMessageA
    ///   test eax, eax; jz .quit
    ///   mov rcx, [rsp+0x20]; lea rdx, [rsp+0x28]
    ///   call IsDialogMessageA
    ///   test eax, eax; jnz .loop ; consumed (Tab/Enter/Esc) → keep going
    ///   lea rcx, [rsp+0x28]
    ///   call DispatchMessageA
    ///   jmp .loop
    /// .quit:
    /// mov rax, result_va        ; EndDialog wrote the result here
    /// mov eax, [rax]
    /// ```
    ///
    /// The `.done` epilogue (`add rsp, 0x60; pop rbx; ret`) is appended by the
    /// caller immediately after this returns, so the caller can take `.done` as
    /// `buf.len()` at return time. All three rel8 branches (`.quit`, `.loop` ×2)
    /// target offsets inside the appended bytes, so the patches are
    /// self-contained.
    ///
    /// Returns `(loop_at, quit_at)` — the absolute offsets of `.loop` and `.quit`
    /// in the buffer, for callers that need programmatic branch targets (both
    /// current encoders append the loop purely for its side effect).
    fn append_modal_loop(&mut self) -> (usize, usize) {
        // .loop:
        let loop_at = self.buf.len();
        // lea rcx, [rsp+0x28] ; xor edx, edx ; xor r8d, r8d ; xor r9d, r9d
        self.buf.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x28]);
        self.buf.extend_from_slice(&[0x31, 0xd2]);
        self.buf.extend_from_slice(&[0x45, 0x31, 0xc0]);
        self.buf.extend_from_slice(&[0x45, 0x31, 0xc9]);
        // call GetMessageA
        self.buf.extend_from_slice(&[0x48, 0xb8]);
        self.buf
            .extend_from_slice(&self.config.get_message_a_va.to_le_bytes());
        self.buf.extend_from_slice(&[0xff, 0xd0]);
        // test eax, eax ; jz .quit
        self.buf.extend_from_slice(&[0x85, 0xc0]);
        let jz_quit = self.buf.len() + 1;
        self.buf.extend_from_slice(&[0x74, 0x00]);
        // mov rcx, [rsp+0x20] ; lea rdx, [rsp+0x28] ; call IsDialogMessageA
        self.buf.extend_from_slice(&[0x48, 0x8b, 0x4c, 0x24, 0x20]);
        self.buf.extend_from_slice(&[0x48, 0x8d, 0x54, 0x24, 0x28]);
        self.buf.extend_from_slice(&[0x48, 0xb8]);
        self.buf
            .extend_from_slice(&self.config.is_dialog_message_a_va.to_le_bytes());
        self.buf.extend_from_slice(&[0xff, 0xd0]);
        // test eax, eax ; jnz .loop (consumed by IsDialogMessageA)
        self.buf.extend_from_slice(&[0x85, 0xc0]);
        let jnz_loop = self.buf.len() + 1;
        self.buf.extend_from_slice(&[0x75, 0x00]);
        // lea rcx, [rsp+0x28] ; call DispatchMessageA ; jmp .loop
        self.buf.extend_from_slice(&[0x48, 0x8d, 0x4c, 0x24, 0x28]);
        self.buf.extend_from_slice(&[0x48, 0xb8]);
        self.buf
            .extend_from_slice(&self.config.dispatch_message_a_va.to_le_bytes());
        self.buf.extend_from_slice(&[0xff, 0xd0]);
        let jmp_loop = self.buf.len() + 1;
        self.buf.extend_from_slice(&[0xeb, 0x00]);
        // .quit: mov rax, result_va ; mov eax, [rax]
        let quit_at = self.buf.len();
        self.buf.extend_from_slice(&[0x48, 0xb8]);
        self.buf
            .extend_from_slice(&self.config.dialog_result_va.to_le_bytes());
        self.buf.extend_from_slice(&[0x8b, 0x00]);

        patch_rel8(self.buf, jz_quit, jz_quit + 1, quit_at);
        patch_rel8(self.buf, jnz_loop, jnz_loop + 1, loop_at);
        patch_rel8(self.buf, jmp_loop, jmp_loop + 1, loop_at);
        (loop_at, quit_at)
    }

    /// `DialogBoxParamA/W` modal-loop body (out-of-line helper).
    ///
    /// Win64 entry: `RCX=hInstance, RDX=lpTemplateName, R8=hWndParent,
    /// R9=lpDialogFunc, [rsp+0x28]=dwInitParam`.
    ///
    /// ```text
    /// push rbx; sub rsp, 0x60     ; rbx = alignment pad (preserved)
    /// mov rax, [rsp+0x90]        ; dwInitParam (caller's 5th arg)
    /// mov [rsp+0x20], rax        ; 5th arg slot for CreateDialogParam — the
    ///                            ; caller places arg5 at [rsp+0x20] so the
    ///                            ; callee reads it at [rsp+0x28] after the
    ///                            ; call pushes the return address
    /// call CreateDialogParamA/W  ; host: build dialog, WM_INITDIALOG bridge
    /// test rax, rax; jnz .created
    ///   mov rax, -1; jmp .done   ; creation failed → DialogBoxParam returns -1
    /// .created:
    /// mov [rsp+0x20], rax        ; hwnd lives in OUR frame — the WM_INITDIALOG
    ///                            ; guest callback clobbers every register, and
    ///                            ; its frame sits BELOW ours, so the stack slot
    ///                            ; survives
    /// .loop: … .quit:
    /// (see [`Self::append_modal_loop`] — shared with the file-dialog loop)
    /// .done:
    /// add rsp, 0x60; pop rbx; ret
    /// ```
    ///
    /// `[rsp+0x90]` = the caller's 5th arg: entry `rsp` = R0, after `push rbx`
    /// (8) + `sub rsp, 0x60` the frame is at R0-0x68, and the caller's stack arg
    /// sits at `[R0+0x28]` = `[rsp+0x68+0x28]` = `[rsp+0x90]`.
    pub(super) fn encode_dialog_box_param(&mut self, create_dialog_va: u64) {
        self.buf.reserve(180);
        // push rbx ; sub rsp, 0x60
        self.buf.extend_from_slice(&[0x53]);
        self.buf.extend_from_slice(&[0x48, 0x83, 0xec, 0x60]);
        // mov rax, [rsp+0x90] ; mov [rsp+0x20], rax
        self.buf
            .extend_from_slice(&[0x48, 0x8b, 0x84, 0x24, 0x90, 0x00, 0x00, 0x00]);
        self.buf.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
        // call CreateDialogParamA/W
        self.buf.extend_from_slice(&[0x48, 0xb8]);
        self.buf.extend_from_slice(&create_dialog_va.to_le_bytes());
        self.buf.extend_from_slice(&[0xff, 0xd0]);
        // test rax, rax ; jnz .created
        self.buf.extend_from_slice(&[0x48, 0x85, 0xc0]);
        let jnz_created = self.buf.len() + 1;
        self.buf.extend_from_slice(&[0x75, 0x00]);
        // mov rax, -1 ; jmp .done
        self.buf
            .extend_from_slice(&[0x48, 0xc7, 0xc0, 0xff, 0xff, 0xff, 0xff]);
        let jmp_done = self.buf.len() + 1;
        self.buf.extend_from_slice(&[0xeb, 0x00]);
        // .created: mov [rsp+0x20], rax  (hwnd slot)
        let created_at = self.buf.len();
        self.buf.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]);
        // .loop → .quit: shared GetMessage/IsDialogMessage/Dispatch modal loop
        let (_loop_at, _quit_at) = self.append_modal_loop();
        // .done: add rsp, 0x60 ; pop rbx ; ret
        let done_at = self.buf.len();
        self.buf.extend_from_slice(&[0x48, 0x83, 0xc4, 0x60]);
        self.buf.push(0x5b);
        self.buf.push(0xc3);

        patch_rel8(self.buf, jnz_created, jnz_created + 1, created_at);
        patch_rel8(self.buf, jmp_done, jmp_done + 1, done_at);
    }
}

impl<'a> StubCtx<'a> {
    pub(super) fn encode_fls_get(&mut self, max_slots: u32) {
        // cmp rcx, max_slots ; jae .zero ; mov rax, gs:[rcx*8 + fls] ; ret
        //
        // GS-relative, not absolute: FLS is per thread, so the slot lives in
        // the running thread's own TEB (`PerThreadTeb`) and a value one thread
        // stores is invisible to the next.
        use wie_cpu::guest_layout::TEB_FLS_SLOTS_OFFSET;
        self.buf.reserve(32);
        self.buf.extend_from_slice(&[0x48, 0x81, 0xf9]);
        self.buf.extend_from_slice(&max_slots.to_le_bytes());
        let jae_imm = self.buf.len() + 1;
        self.buf.extend_from_slice(&[0x73, 0x00]);
        self.buf.extend_from_slice(&[0x65, 0x48, 0x8b, 0x04, 0xcd]);
        self.buf.extend_from_slice(
            &u32::try_from(TEB_FLS_SLOTS_OFFSET)
                .unwrap_or(0)
                .to_le_bytes(),
        );
        self.buf.push(0xc3);
        let zero_at = self.buf.len();
        self.buf.extend_from_slice(&[0x31, 0xc0, 0xc3]);
        patch_rel8(self.buf, jae_imm, jae_imm + 1, zero_at);
    }

    pub(super) fn encode_fls_set(&mut self, max_slots: u32) {
        // cmp rcx, max_slots ; jae .fail ; mov gs:[rcx*8 + fls], rdx ; return TRUE
        use wie_cpu::guest_layout::TEB_FLS_SLOTS_OFFSET;
        self.buf.reserve(40);
        self.buf.extend_from_slice(&[0x48, 0x81, 0xf9]);
        self.buf.extend_from_slice(&max_slots.to_le_bytes());
        let jae_imm = self.buf.len() + 1;
        self.buf.extend_from_slice(&[0x73, 0x00]);
        self.buf.extend_from_slice(&[0x65, 0x48, 0x89, 0x14, 0xcd]);
        self.buf.extend_from_slice(
            &u32::try_from(TEB_FLS_SLOTS_OFFSET)
                .unwrap_or(0)
                .to_le_bytes(),
        );
        self.buf.extend_from_slice(&[0xb8, 0x01, 0x00, 0x00, 0x00]);
        self.buf.push(0xc3);
        let fail_at = self.buf.len();
        self.buf.extend_from_slice(&[0x31, 0xc0, 0xc3]);
        patch_rel8(self.buf, jae_imm, jae_imm + 1, fail_at);
    }
}

/// `GetCurrentThreadId`: `mov eax, gs:[TEB.ClientId.UniqueThread] ; ret`.
///
/// A GS-relative read of the *running* thread's own TEB, so the id is correct
/// with no host stop.
pub(super) fn encode_current_thread_id() -> Vec<u8> {
    use wie_cpu::guest_layout::TEB_CLIENT_ID_THREAD_OFFSET;
    let mut buf = Vec::with_capacity(10);
    buf.extend_from_slice(&[0x65, 0x8b, 0x04, 0x25]);
    buf.extend_from_slice(
        &u32::try_from(TEB_CLIENT_ID_THREAD_OFFSET)
            .unwrap_or(0)
            .to_le_bytes(),
    );
    buf.push(0xc3);
    buf
}

/// `GetCurrentProcessId`: `mov eax, gs:[TEB.ClientId.UniqueProcess] ; ret`.
///
/// A GS-relative read of the running process's own TEB, mirroring
/// [`encode_current_thread_id`]: the session writes its pid into every TEB it
/// creates, so the in-guest answer and the host handler share one source.
pub(super) fn encode_current_process_id() -> Vec<u8> {
    use wie_cpu::guest_layout::TEB_CLIENT_ID_PROCESS_OFFSET;
    let mut buf = Vec::with_capacity(10);
    buf.extend_from_slice(&[0x65, 0x8b, 0x04, 0x25]);
    buf.extend_from_slice(
        &u32::try_from(TEB_CLIENT_ID_PROCESS_OFFSET)
            .unwrap_or(0)
            .to_le_bytes(),
    );
    buf.push(0xc3);
    buf
}

/// `TlsGetValue(index)`: clear the last error, then load the TEB slot.
pub(super) fn encode_tls_get(fallback_va: u64) -> Vec<u8> {
    use wie_cpu::guest_layout::{TEB_LAST_ERROR_OFFSET, TEB_TLS_SLOT_COUNT, TEB_TLS_SLOTS_OFFSET};
    let byte = |value: u64| u8::try_from(value).unwrap_or(0);
    let disp = |offset: u64| u32::try_from(offset).unwrap_or(0).to_le_bytes();
    // mov ecx, ecx (the index is a DWORD) ; cmp ecx, count ; jae .host
    let mut buf = vec![0x89, 0xc9, 0x83, 0xf9, byte(TEB_TLS_SLOT_COUNT)];
    let jae_imm = buf.len() + 1;
    buf.extend_from_slice(&[0x73, 0x00]);
    // mov dword gs:[last_error], 0
    buf.extend_from_slice(&[0x65, 0xc7, 0x04, 0x25]);
    buf.extend_from_slice(&disp(TEB_LAST_ERROR_OFFSET));
    buf.extend_from_slice(&[0; 4]);
    // mov rax, gs:[rcx*8 + slots] ; ret
    buf.extend_from_slice(&[0x65, 0x48, 0x8b, 0x04, 0xcd]);
    buf.extend_from_slice(&disp(TEB_TLS_SLOTS_OFFSET));
    buf.push(0xc3);
    // .host: mov rax, fallback ; jmp rax
    let host_at = buf.len();
    buf.extend_from_slice(&[0x48, 0xb8]);
    buf.extend_from_slice(&fallback_va.to_le_bytes());
    buf.extend_from_slice(&[0xff, 0xe0]);
    patch_rel8(&mut buf, jae_imm, jae_imm + 1, host_at);
    buf
}

/// `gs:[TEB.ClientId.UniqueThread]` as the SIB + disp32 of a `mov r32, gs:[..]`.
fn teb_thread_id_operand() -> [u8; 5] {
    let offset = u32::try_from(wie_cpu::guest_layout::TEB_CLIENT_ID_THREAD_OFFSET).unwrap_or(0);
    let [a, b, c, d] = offset.to_le_bytes();
    [0x25, a, b, c, d]
}

/// `mov rax, fallback ; jmp rax`, with the rel8 branches at `from` aimed at it.
fn append_host_fallback(buf: &mut Vec<u8>, from: &[usize], fallback_va: u64) {
    let host_at = buf.len();
    buf.extend_from_slice(&[0x48, 0xb8]);
    buf.extend_from_slice(&fallback_va.to_le_bytes());
    buf.extend_from_slice(&[0xff, 0xe0]);
    for &imm in from {
        patch_rel8(buf, imm, imm + 1, host_at);
    }
}

/// The body of one [`FastPath`]; everything it does not handle jumps to the host
/// with the arguments the handler reads still in their registers.
pub(super) fn encode_or_host(fast: FastPath, fallback_va: u64) -> Vec<u8> {
    let (mut buf, to_host) = match fast {
        FastPath::SrwAcquire => encode_srw_acquire(false),
        FastPath::SrwTryAcquire => encode_srw_acquire(true),
        FastPath::SrwRelease => encode_srw_release(),
        FastPath::CsEnter => encode_cs_enter(false),
        FastPath::CsTryEnter => encode_cs_enter(true),
        FastPath::CsLeave => encode_cs_leave(),
        FastPath::InitOnceExecute => encode_init_once(false),
        FastPath::InitOnceBegin => encode_init_once(true),
        FastPath::CharCase { upper } => encode_char_case(upper),
    };
    append_host_fallback(&mut buf, &to_host, fallback_va);
    buf
}

/// A stub body and the rel8 operands in it that lead to the host fallback.
type FastBody = (Vec<u8>, Vec<usize>);

/// Append `code`, whose last byte is the rel8 of a branch, and return where that
/// byte is.
fn branch(buf: &mut Vec<u8>, code: &[u8]) -> usize {
    buf.extend_from_slice(code);
    buf.len() - 1
}

/// Aim the rel8 at `imm` at the end of `buf`.
fn land(buf: &mut [u8], imm: usize) {
    let here = buf.len();
    patch_rel8(buf, imm, imm + 1, here);
}

/// `mov eax, 1`.
const RETURN_TRUE: [u8; 5] = [0xb8, 1, 0, 0, 0];

/// `[Try]AcquireSRWLockExclusive(lock)`: 0 → this thread's TID, else the host.
fn encode_srw_acquire(returns_true: bool) -> FastBody {
    let mut buf = Vec::with_capacity(48);
    // test rcx, rcx ; jz .host
    let null = branch(&mut buf, &[0x48, 0x85, 0xc9, 0x74, 0]);
    // mov edx, gs:[tid]
    buf.extend_from_slice(&[0x65, 0x8b, 0x14]);
    buf.extend_from_slice(&teb_thread_id_operand());
    // xor eax, eax ; lock cmpxchg [rcx], rdx ; jne .host
    let held = branch(
        &mut buf,
        &[0x31, 0xc0, 0xf0, 0x48, 0x0f, 0xb1, 0x11, 0x75, 0],
    );
    if returns_true {
        buf.extend_from_slice(&RETURN_TRUE);
    }
    buf.push(0xc3);
    (buf, vec![null, held])
}

/// `ReleaseSRWLockExclusive(lock)`: this thread's TID → 0, else the host.
fn encode_srw_release() -> FastBody {
    let mut buf = Vec::with_capacity(48);
    // test rcx, rcx ; jz .host
    let null = branch(&mut buf, &[0x48, 0x85, 0xc9, 0x74, 0]);
    // mov eax, gs:[tid]
    buf.extend_from_slice(&[0x65, 0x8b, 0x04]);
    buf.extend_from_slice(&teb_thread_id_operand());
    // xor edx, edx ; lock cmpxchg [rcx], rdx ; jne .host ; ret
    let marked = branch(
        &mut buf,
        &[0x31, 0xd2, 0xf0, 0x48, 0x0f, 0xb1, 0x11, 0x75, 0],
    );
    buf.push(0xc3);
    (buf, vec![null, marked])
}

/// `[Try]EnterCriticalSection(cs)`: `LockCount` -1 → 0 makes this thread the
/// owner; a section it already owns is entered once more. The offsets are
/// `LockCount` +8, `RecursionCount` +12, `OwningThread` +16.
///
/// ```text
///   test rcx, rcx ; jz .host
///   mov edx, gs:[tid]
///   mov eax, -1 ; xor r8d, r8d ; lock cmpxchg [rcx+8], r8d ; jne .held
///   mov dword [rcx+12], 1 ; mov [rcx+16], rdx ; ret
/// .held:
///   cmp [rcx+16], rdx ; jne .host
///   inc dword [rcx+12] ; ret
/// ```
fn encode_cs_enter(returns_true: bool) -> FastBody {
    let mut buf = Vec::with_capacity(96);
    let null = branch(&mut buf, &[0x48, 0x85, 0xc9, 0x74, 0]);
    buf.extend_from_slice(&[0x65, 0x8b, 0x14]);
    buf.extend_from_slice(&teb_thread_id_operand());
    buf.extend_from_slice(&[0xb8, 0xff, 0xff, 0xff, 0xff, 0x45, 0x31, 0xc0]);
    let held = branch(&mut buf, &[0xf0, 0x44, 0x0f, 0xb1, 0x41, 0x08, 0x75, 0]);
    buf.extend_from_slice(&[0xc7, 0x41, 0x0c, 1, 0, 0, 0]);
    buf.extend_from_slice(&[0x48, 0x89, 0x51, 0x10]);
    if returns_true {
        buf.extend_from_slice(&RETURN_TRUE);
    }
    buf.push(0xc3);
    land(&mut buf, held);
    let foreign = branch(&mut buf, &[0x48, 0x39, 0x51, 0x10, 0x75, 0]);
    buf.extend_from_slice(&[0xff, 0x41, 0x0c]);
    if returns_true {
        buf.extend_from_slice(&RETURN_TRUE);
    }
    buf.push(0xc3);
    (buf, vec![null, foreign])
}

/// `LeaveCriticalSection(cs)`: the mirror of [`encode_cs_enter`].
///
/// ```text
///   test rcx, rcx ; jz .host
///   mov edx, gs:[tid] ; cmp [rcx+16], rdx ; jne .host
///   cmp dword [rcx+12], 1 ; ja .nested
///   cmp dword [rcx+8], 0 ; jne .host          ; a thread is parked
///   mov dword [rcx+12], 0 ; mov qword [rcx+16], 0
///   xor eax, eax ; mov r8d, -1 ; lock cmpxchg [rcx+8], r8d ; jne .marked
///   ret
/// .marked:                                    ; it parked just now: the section
///   mov [rcx+16], rdx                         ; is still held, so the host gets
///   mov dword [rcx+12], 1 ; jmp .host         ; it whole
/// .nested:
///   dec dword [rcx+12] ; ret
/// ```
fn encode_cs_leave() -> FastBody {
    let mut buf = Vec::with_capacity(112);
    let null = branch(&mut buf, &[0x48, 0x85, 0xc9, 0x74, 0]);
    buf.extend_from_slice(&[0x65, 0x8b, 0x14]);
    buf.extend_from_slice(&teb_thread_id_operand());
    let foreign = branch(&mut buf, &[0x48, 0x39, 0x51, 0x10, 0x75, 0]);
    let nested = branch(&mut buf, &[0x83, 0x79, 0x0c, 1, 0x77, 0]);
    let contended = branch(&mut buf, &[0x83, 0x79, 0x08, 0, 0x75, 0]);
    buf.extend_from_slice(&[0xc7, 0x41, 0x0c, 0, 0, 0, 0]);
    buf.extend_from_slice(&[0x48, 0xc7, 0x41, 0x10, 0, 0, 0, 0]);
    buf.extend_from_slice(&[0x31, 0xc0, 0x41, 0xb8, 0xff, 0xff, 0xff, 0xff]);
    let marked = branch(&mut buf, &[0xf0, 0x44, 0x0f, 0xb1, 0x41, 0x08, 0x75, 0]);
    buf.push(0xc3);
    land(&mut buf, marked);
    buf.extend_from_slice(&[0x48, 0x89, 0x51, 0x10]);
    buf.extend_from_slice(&[0xc7, 0x41, 0x0c, 1, 0, 0, 0]);
    let restored = branch(&mut buf, &[0xeb, 0]);
    land(&mut buf, nested);
    buf.extend_from_slice(&[0xff, 0x49, 0x0c, 0xc3]);
    (buf, vec![null, foreign, contended, restored])
}

/// `InitOnceExecuteOnce(once, fn, param, *context)`, or with `begin`
/// `InitOnceBeginInitialize(once, flags, *pending, *context)`, of a word whose
/// low two bits say "complete": hand the context back and return TRUE.
///
/// ```text
///   test rcx, rcx ; jz .host
///   test rdx, rdx ; jz .host                  ; ExecuteOnce only
///   mov rax, [rcx] ; mov r10d, eax ; and r10d, 3 ; cmp r10d, 2 ; jne .host
///   test r9, r9 ; jz .no_context ; and rax, -4 ; mov [r9], rax
/// .no_context:
///   test r8, r8 ; jz .done ; mov dword [r8], 0   ; BeginInitialize only
/// .done:
///   mov eax, 1 ; ret
/// ```
fn encode_init_once(begin: bool) -> FastBody {
    let mut buf = Vec::with_capacity(80);
    let mut to_host = vec![branch(&mut buf, &[0x48, 0x85, 0xc9, 0x74, 0])];
    if !begin {
        to_host.push(branch(&mut buf, &[0x48, 0x85, 0xd2, 0x74, 0]));
    }
    buf.extend_from_slice(&[0x48, 0x8b, 0x01, 0x41, 0x89, 0xc2]);
    buf.extend_from_slice(&[0x41, 0x83, 0xe2, 3]);
    to_host.push(branch(&mut buf, &[0x41, 0x83, 0xfa, 2, 0x75, 0]));
    let no_context = branch(&mut buf, &[0x4d, 0x85, 0xc9, 0x74, 0]);
    buf.extend_from_slice(&[0x48, 0x83, 0xe0, 0xfc, 0x49, 0x89, 0x01]);
    land(&mut buf, no_context);
    if begin {
        let done = branch(&mut buf, &[0x4d, 0x85, 0xc0, 0x74, 0]);
        buf.extend_from_slice(&[0x41, 0xc7, 0x00, 0, 0, 0, 0]);
        land(&mut buf, done);
    }
    buf.extend_from_slice(&RETURN_TRUE);
    buf.push(0xc3);
    (buf, to_host)
}

/// `CharUpperW(c)` / `CharLowerW(c)` of a character rather than a string
/// (below 0x10000): ASCII letters change case, as in the host handler.
///
/// ```text
///   cmp rcx, 0xffff ; ja .host
///   mov eax, ecx ; lea edx, [rcx - 'a'] ; cmp edx, 25 ; ja .done
///   xor eax, 0x20
/// .done: ret
/// ```
fn encode_char_case(upper: bool) -> FastBody {
    let mut buf = Vec::with_capacity(40);
    let string = branch(&mut buf, &[0x48, 0x81, 0xf9, 0xff, 0xff, 0, 0, 0x77, 0]);
    // The displacement is minus the first letter that changes.
    let first = if upper { 0x9f } else { 0xbf };
    buf.extend_from_slice(&[0x89, 0xc8, 0x8d, 0x51, first]);
    let done = branch(&mut buf, &[0x83, 0xfa, 25, 0x77, 0]);
    buf.extend_from_slice(&[0x83, 0xf0, 0x20]);
    land(&mut buf, done);
    buf.push(0xc3);
    (buf, vec![string])
}

pub(super) fn encode_load_u32_table(table_va: u64, max_index: u32) -> Vec<u8> {
    // cmp rcx, max ; jae .zero
    // mov rax, table ; mov eax, [rax+rcx*4] ; ret
    // .zero: xor eax,eax ; ret
    let mut buf = Vec::with_capacity(32);
    buf.extend_from_slice(&[0x48, 0x81, 0xf9]);
    buf.extend_from_slice(&max_index.to_le_bytes());
    let jae_imm = buf.len() + 1;
    buf.extend_from_slice(&[0x73, 0x00]);
    buf.extend_from_slice(&[0x48, 0xb8]);
    buf.extend_from_slice(&table_va.to_le_bytes());
    buf.extend_from_slice(&[0x8b, 0x04, 0x88]); // mov eax, [rax+rcx*4]
    buf.push(0xc3);
    let zero_at = buf.len();
    buf.extend_from_slice(&[0x31, 0xc0, 0xc3]);
    patch_rel8(&mut buf, jae_imm, jae_imm + 1, zero_at);
    buf
}

/// `GetTickCount` / `timeGetTime` / `GetTickCount64` body: milliseconds from
/// the hardware counter, computed in guest code.
///
/// ```text
/// rdtsc                 ; edx:eax = counter ticks
/// shl rdx, 32
/// or  rax, rdx          ; rax = ticks
/// mov rcx, multiplier   ; round(2^64 * 1000 / counter_hz)
/// mul rcx               ; rdx:rax = ticks * multiplier
/// mov rax, rdx          ; high half = milliseconds  (wide)
/// mov eax, edx          ; ... or the low dword only (32-bit ABI)
/// ret
/// ```
///
/// `rdtsc` is the guest's only reach for the counter, and both backends lower
/// it to the same 24 MHz host clock ([`wie_cpu::clock`]), so this body is
/// backend-independent. Why it is worth a stub at all: the table-reading form
/// this replaced returns a value the host wrote at the previous leg, so a guest
/// waiting on it — a frame limiter polling `GetTickCount` — cannot see time
/// pass until the leg ends, and burns a whole preemption slice per wait.
pub(super) fn encode_clock_from_counter(multiplier: u64, wide: bool) -> Vec<u8> {
    let mut buf = Vec::with_capacity(32);
    buf.extend_from_slice(&[0x0f, 0x31]); // rdtsc
    buf.extend_from_slice(&[0x48, 0xc1, 0xe2, 0x20]); // shl rdx, 32
    buf.extend_from_slice(&[0x48, 0x09, 0xd0]); // or rax, rdx
    buf.extend_from_slice(&[0x48, 0xb9]); // mov rcx, imm64
    buf.extend_from_slice(&multiplier.to_le_bytes());
    buf.extend_from_slice(&[0x48, 0xf7, 0xe1]); // mul rcx
    if wide {
        buf.extend_from_slice(&[0x48, 0x89, 0xd0]); // mov rax, rdx
    } else {
        buf.extend_from_slice(&[0x89, 0xd0]); // mov eax, edx (zero-extends)
    }
    buf.push(0xc3);
    buf
}

/// `QueryPerformanceCounter` body: `*rcx = rdtsc` in QPF units, return TRUE.
///
/// RCX is the output pointer, so the multiplier goes through R8 (a scratch
/// register in the Win64 argument convention, not a callee-saved one).
///
/// ```text
/// rdtsc                 ; shl rdx, 32 ; or rax, rdx
/// mov r8, multiplier    ; mul r8
/// mov [rcx], rdx        ; mov eax, 1 ; ret
/// ```
pub(super) fn encode_clock_pointer_from_counter(multiplier: u64) -> Vec<u8> {
    let mut buf = Vec::with_capacity(40);
    buf.extend_from_slice(&[0x0f, 0x31]); // rdtsc
    buf.extend_from_slice(&[0x48, 0xc1, 0xe2, 0x20]); // shl rdx, 32
    buf.extend_from_slice(&[0x48, 0x09, 0xd0]); // or rax, rdx
    buf.extend_from_slice(&[0x49, 0xb8]); // mov r8, imm64
    buf.extend_from_slice(&multiplier.to_le_bytes());
    buf.extend_from_slice(&[0x49, 0xf7, 0xe0]); // mul r8
    buf.extend_from_slice(&[0x48, 0x89, 0x11]); // mov [rcx], rdx
    buf.extend_from_slice(&[0xb8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1
    buf.push(0xc3);
    buf
}

/// `GetSystemTimeAsFileTime` / `QueryPerformanceCounter` body: copy one u64
/// clock-table slot through the guest pointer in RCX (out-of-line helper).
///
/// ```text
/// mov rax, slot_va       ; mov rdx, [rax]  ; load the table slot
/// test rcx, rcx          ; NULL pointer → skip the store (host semantics)
/// jz  .skip
/// mov [rcx], rdx
/// .skip: (mov eax, 1 ;) ret     ; ret_one → QPC/QPF returns TRUE
/// ```
pub(super) fn encode_copy_u64_to_ptr(slot_va: u64, ret_one: bool) -> Vec<u8> {
    let mut buf = Vec::with_capacity(32);
    buf.extend_from_slice(&[0x48, 0xb8]); // mov rax, imm64
    buf.extend_from_slice(&slot_va.to_le_bytes());
    buf.extend_from_slice(&[0x48, 0x8b, 0x10]); // mov rdx, [rax]
    buf.extend_from_slice(&[0x48, 0x85, 0xc9]); // test rcx, rcx
    let jz_imm = buf.len() + 1;
    buf.extend_from_slice(&[0x74, 0x00]); // jz .skip (patched)
    buf.extend_from_slice(&[0x48, 0x89, 0x11]); // mov [rcx], rdx
    let skip_at = buf.len();
    if ret_one {
        buf.extend_from_slice(&[0xb8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1
    }
    buf.push(0xc3);
    patch_rel8(&mut buf, jz_imm, jz_imm + 1, skip_at);
    buf
}

impl<'a> StubCtx<'a> {
    /// `GetCurrentDirectoryW` per Microsoft Learn:
    /// - success: return chars written **excluding** NUL
    /// - buffer too small / size query: return required size **including** NUL
    /// - size query: `nBufferLength == 0` and `lpBuffer == NULL` (we also treat
    ///   null buffer as size query, matching common app patterns and host)
    pub(super) fn encode_get_current_directory_w(&mut self) {
        // Layout: [u32 char_count][u16 path...][u16 0]
        // RCX = nBufferLength, RDX = lpBuffer
        //
        // mov r8, cwd_blob
        // mov eax, [r8]              ; char_count
        // lea r9d, [eax+1]           ; required_with_nul
        // test rdx, rdx
        // jz .need_size
        // test rcx, rcx
        // jz .need_size
        // cmp rcx, rax               ; need length > char_count (room for NUL)
        // jbe .need_size
        // ; copy (char_count+1) UTF-16 units to [rdx]
        // push rsi / rdi
        // lea rsi, [r8+4]
        // mov rdi, rdx
        // lea ecx, [eax+1]
        // rep movsw
        // pop rdi / rsi
        // ; eax still char_count (rep uses ecx only)
        // ret
        // .need_size: mov eax, r9d ; ret
        self.buf.reserve(80);
        self.buf.extend_from_slice(&[0x49, 0xb8]); // mov r8, imm64
        self.buf
            .extend_from_slice(&self.config.cwd_blob_va.to_le_bytes());
        self.buf.extend_from_slice(&[0x41, 0x8b, 0x00]); // mov eax, [r8]
        self.buf.extend_from_slice(&[0x44, 0x8d, 0x48, 0x01]); // lea r9d, [rax+1]
        self.buf.extend_from_slice(&[0x48, 0x85, 0xd2]); // test rdx, rdx
        let jz1 = self.buf.len() + 1;
        self.buf.extend_from_slice(&[0x74, 0x00]); // jz .need_size
        self.buf.extend_from_slice(&[0x48, 0x85, 0xc9]); // test rcx, rcx
        let jz2 = self.buf.len() + 1;
        self.buf.extend_from_slice(&[0x74, 0x00]);
        self.buf.extend_from_slice(&[0x48, 0x39, 0xc1]); // cmp rcx, rax
        let jbe = self.buf.len() + 1;
        self.buf.extend_from_slice(&[0x76, 0x00]); // jbe .need_size
        // preserve RSI/RDI (Win64 non-volatiles)
        self.buf.extend_from_slice(&[0x56, 0x57]); // push rsi, rdi
        self.buf.extend_from_slice(&[0x49, 0x8d, 0x70, 0x04]); // lea rsi, [r8+4]
        self.buf.extend_from_slice(&[0x48, 0x89, 0xd7]); // mov rdi, rdx
        self.buf.extend_from_slice(&[0x8d, 0x48, 0x01]); // lea ecx, [rax+1]
        // `66` makes it word-sized: a bare `f3 a5` is `rep movsd` and copies
        // twice the bytes, past the end of a buffer sized to the path.
        self.buf.extend_from_slice(&[0x66, 0xf3, 0xa5]); // rep movsw
        self.buf.extend_from_slice(&[0x5f, 0x5e]); // pop rdi, rsi
        // restore eax = char_count (destroyed by lea ecx if we only used eax — eax intact)
        self.buf.push(0xc3);
        let need_size = self.buf.len();
        self.buf.extend_from_slice(&[0x44, 0x89, 0xc8]); // mov eax, r9d
        self.buf.push(0xc3);
        patch_rel8(self.buf, jz1, jz1 + 1, need_size);
        patch_rel8(self.buf, jz2, jz2 + 1, need_size);
        patch_rel8(self.buf, jbe, jbe + 1, need_size);
    }
}
