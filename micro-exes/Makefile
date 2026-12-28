# Build PE64 micro-tests for WIE.
# Requires: x86_64-w64-mingw32-gcc, x86_64-w64-mingw32-g++ (Homebrew mingw-w64).
# Clean room: freestanding micros + one ordinary CRT-linked program.

# Force mingw cross-compiler (do not use make's default CC=cc).
MINGW_CC   ?= x86_64-w64-mingw32-gcc
MINGW_CXX  ?= x86_64-w64-mingw32-g++
WINDRES    ?= x86_64-w64-mingw32-windres
DLLTOOL    ?= x86_64-w64-mingw32-dlltool

OUT      := out
CFLAGS   := -O2 -ffreestanding -fno-stack-protector -fno-asynchronous-unwind-tables
LDFLAGS  := -nostdlib -Wl,--subsystem,console -Wl,--entry,entry
# Ordinary CRT-linked apps (independent-style): full toolchain defaults.
CRT_CFLAGS := -O2

.PHONY: all clean heap_alloc process_ids heap_core heap_stress heap_create_stress write_file read_file modules relative_path crt_hello long_loop chain_hops cpu_math div_rem cpu_string cpu_fp winapi_heap cli_args tls_basic cs_reenter thread_create_join cs_two_threads event_handshake interlocked_basic mt_stress vfs_roundtrip rep_lengths cross_page_smc mt_contention mt_worker_fault terminate_self mt_atomics mt_cas128 console_hello console_cells pt_basic pt_cond rand_test snake cpp_exes dll_tests game_exes interactive_exes ucrt_coverage gui_exes print_bmp version_query crypt_hash setupapi_list dbghelp_stub gdi_alpha ime_noop ws2_echo http_get ole_com shell_folders reg_roundtrip user32_enum user32_char desktop_details gdi_regions comctl_toolbar winmm_audio msvcrt_gaps wininet_http gl_quad gl_core dir_watch ole_clip font_enum child_proc spawn_child worker_spawn mbwc_lasterror istextunicode cpu_rare_int cpu_rare_sys cpu_rare_x87 cpu_rare_simd gui_d3d9_bench wine_primordial_dlls wine_wave3_dlls iocp_park mojo_pipe xproc_dup xproc_mem xproc_share ntdll_syscall suspended_spawn tp_wait_connect tp_wait_crt srw_two_threads sync_in_guest interlocked_mixed load_extended_path exe_exports pipe_connect_overlapped file_info_ex hostname_w blockfile_seq smc_two_threads exit_spinning_worker vmaskmov_tail com_mmdevice com_tf_threadmgr d3d11_video_device vcpu_yield tls_hello file_coherence ws2_addr_sort exit_flush backup_write_coherence udp_peek vcpu_primary_lend rename_coherence timer_queue inherit_file ctrl_c mt_worker_handler shell_open_url

all: heap_alloc process_ids heap_core heap_stress heap_create_stress write_file read_file modules relative_path crt_hello long_loop chain_hops cpu_math div_rem cpu_string cpu_fp winapi_heap cli_args tls_basic cs_reenter thread_create_join cs_two_threads event_handshake interlocked_basic mt_stress vfs_roundtrip rep_lengths cross_page_smc mt_contention mt_worker_fault stack_churn terminate_self mt_atomics mt_cas128 console_hello console_cells pt_basic pt_cond rand_test snake cpp_exes game_exes interactive_exes dll_tests ucrt_coverage gui_exes version_query crypt_hash setupapi_list dbghelp_stub gdi_alpha ime_noop ws2_echo http_get ole_com shell_folders reg_roundtrip user32_enum user32_char desktop_details gdi_regions comctl_toolbar winmm_audio msvcrt_gaps wininet_http gl_quad gl_core dir_watch ole_clip font_enum child_proc spawn_child worker_spawn mbwc_lasterror istextunicode cpu_rare_int cpu_rare_sys cpu_rare_x87 cpu_rare_simd gui_d3d9_bench wine_primordial_dlls wine_wave3_dlls iocp_park mojo_pipe xproc_dup xproc_mem xproc_share suspended_spawn tp_wait_connect tp_wait_crt srw_two_threads sync_in_guest interlocked_mixed load_extended_path exe_exports pipe_connect_overlapped file_info_ex hostname_w blockfile_seq smc_two_threads exit_spinning_worker vmaskmov_tail com_mmdevice com_tf_threadmgr d3d11_video_device vcpu_yield tls_hello file_coherence ws2_addr_sort exit_flush backup_write_coherence udp_peek vcpu_primary_lend rename_coherence timer_queue inherit_file ctrl_c mt_worker_handler shell_open_url

$(OUT):
	mkdir -p $(OUT)

heap_alloc: $(OUT)/heap_alloc.exe
process_ids: $(OUT)/process_ids.exe
heap_core: $(OUT)/heap_core.exe
heap_stress: $(OUT)/heap_stress.exe
heap_create_stress: $(OUT)/heap_create_stress.exe
write_file: $(OUT)/write_file.exe
read_file: $(OUT)/read_file.exe
modules: $(OUT)/modules.exe
relative_path: $(OUT)/relative_path.exe
crt_hello: $(OUT)/crt_hello.exe
long_loop: $(OUT)/long_loop.exe
chain_hops: $(OUT)/chain_hops.exe
cpu_math: $(OUT)/cpu_math.exe
div_rem: $(OUT)/div_rem.exe
cpu_string: $(OUT)/cpu_string.exe
cpu_fp: $(OUT)/cpu_fp.exe
winapi_heap: $(OUT)/winapi_heap.exe
cli_args: $(OUT)/cli_args.exe
tls_basic: $(OUT)/tls_basic.exe
cs_reenter: $(OUT)/cs_reenter.exe
thread_create_join: $(OUT)/thread_create_join.exe
cs_two_threads: $(OUT)/cs_two_threads.exe
event_handshake: $(OUT)/event_handshake.exe
iocp_park: $(OUT)/iocp_park.exe
interlocked_basic: $(OUT)/interlocked_basic.exe
mt_stress: $(OUT)/mt_stress.exe
vfs_roundtrip: $(OUT)/vfs_roundtrip.exe
rep_lengths: $(OUT)/rep_lengths.exe
cross_page_smc: $(OUT)/cross_page_smc.exe
sib_copy: $(OUT)/sib_copy.exe
mt_contention: $(OUT)/mt_contention.exe
mt_atomics: $(OUT)/mt_atomics.exe
mt_cas128: $(OUT)/mt_cas128.exe
cpu_rare_int: $(OUT)/cpu_rare_int.exe
cpu_rare_sys: $(OUT)/cpu_rare_sys.exe
cpu_rare_x87: $(OUT)/cpu_rare_x87.exe
cpu_rare_simd: $(OUT)/cpu_rare_simd.exe
mt_worker_fault: $(OUT)/mt_worker_fault.exe
stack_churn: $(OUT)/stack_churn.exe
terminate_self: $(OUT)/terminate_self.exe
console_hello: $(OUT)/console_hello.exe
console_cells: $(OUT)/console_cells.exe
pt_basic: $(OUT)/pt_basic.exe
pt_cond: $(OUT)/pt_cond.exe
rand_test: $(OUT)/rand_test.exe
snake: $(OUT)/snake.exe
seh_access_violation: $(OUT)/seh_access_violation.exe
seh_div_zero: $(OUT)/seh_div_zero.exe
print_bmp: $(OUT)/print_bmp.exe
version_query: $(OUT)/version_query.exe
istextunicode: $(OUT)/istextunicode.exe
setupapi_list: $(OUT)/setupapi_list.exe
dbghelp_stub: $(OUT)/dbghelp_stub.exe
crypt_hash: $(OUT)/crypt_hash.exe
wine_primordial_dlls: $(OUT)/wine_primordial_dlls.exe
wine_wave3_dlls: $(OUT)/wine_wave3_dlls.exe

# Print-DC pipeline (P1a): CreateDCW → StartDocW → StartPage/EndPage → EndDoc.
$(OUT)/print_bmp.exe: print_bmp/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32 -lgdi32
	@echo "built $@"

# ---- Правила для отдельных .exe ----
$(OUT)/heap_alloc.exe: heap_alloc/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/process_ids.exe: process_ids/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/heap_core.exe: heap_core/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# HEAP (heap_stress): 8 threads, interleaved HeapAlloc/HeapFree of mixed sizes,
# cross-thread frees through a CRITICAL_SECTION mailbox, full-block pattern
# verification (double hand-out / write-after-free) and a per-thread cache flush
# at thread exit.
$(OUT)/heap_stress.exe: heap_stress/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# HEAP (heap_create_stress): four HeapCreate heaps (growable, HEAP_ZERO_MEMORY,
# fixed 1 MiB, HEAP_NO_SERIALIZE) under 8 threads with per-heap mailboxes for
# cross-thread frees, HeapReAlloc growth, a wrong-heap free that must be refused,
# and a HeapDestroy while the other heaps stay live.
$(OUT)/heap_create_stress.exe: heap_create_stress/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/write_file.exe: write_file/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/read_file.exe: read_file/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/modules.exe: modules/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/relative_path.exe: relative_path/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# Normal Windows console + CRT (UCRT api-ms-win-crt-*), not freestanding.
$(OUT)/crt_hello.exe: crt_hello/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

$(OUT)/console_hello.exe: console_hello/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

$(OUT)/console_cells.exe: console_cells/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

$(OUT)/pt_basic.exe: pt_basic/main.c | $(OUT)
	$(MINGW_CC) -O2 -o $@ $< -lpthread -lkernel32
	@echo "built $@"

$(OUT)/pt_cond.exe: pt_cond/main.c | $(OUT)
	$(MINGW_CC) -O2 -o $@ $< -lpthread -lkernel32
	@echo "built $@"

$(OUT)/rand_test.exe: rand_test/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

$(OUT)/long_loop.exe: long_loop/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/chain_hops.exe: chain_hops/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/cpu_math.exe: cpu_math/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/div_rem.exe: div_rem/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/cpu_string.exe: cpu_string/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/cpu_fp.exe: cpu_fp/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/winapi_heap.exe: winapi_heap/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/cli_args.exe: cli_args/main.c cli_args/parse.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ cli_args/main.c cli_args/parse.c -lkernel32
	@echo "built $@"

$(OUT)/tls_basic.exe: tls_basic/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/cs_reenter.exe: cs_reenter/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/thread_create_join.exe: thread_create_join/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/cs_two_threads.exe: cs_two_threads/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32

# One SRWLOCK contended by four threads (srw_two_threads): the lock word must be
# updated atomically on every backend, or two threads both take it.
srw_two_threads: $(OUT)/srw_two_threads.exe

$(OUT)/srw_two_threads.exe: srw_two_threads/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32

# The synchronisation APIs that stubs answer in the guest (sync_in_guest): stubs
# and host handlers must keep one protocol, under contention too.
sync_in_guest: $(OUT)/sync_in_guest.exe

$(OUT)/sync_in_guest.exe: sync_in_guest/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32 -luser32 -lsynchronization

# The Interlocked* API racing inline locked instructions (interlocked_mixed): the
# host handler must update guest memory atomically, not read-then-write.
interlocked_mixed: $(OUT)/interlocked_mixed.exe

$(OUT)/interlocked_mixed.exe: interlocked_mixed/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# LoadLibraryExW on a `\\?\`-prefixed full path (load_extended_path): how node's
# dlopen names every native addon.
load_extended_path: $(OUT)/load_extended_path.exe

$(OUT)/load_extended_path.exe: load_extended_path/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/event_handshake.exe: event_handshake/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/iocp_park.exe: iocp_park/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/interlocked_basic.exe: interlocked_basic/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/mt_stress.exe: mt_stress/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/vfs_roundtrip.exe: vfs_roundtrip/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# Multi-threaded contention + guest-memory benchmark (argv-configurable).
$(OUT)/mt_contention.exe: mt_contention/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) -fno-tree-vectorize $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/mt_atomics.exe: mt_atomics/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/mt_cas128.exe: mt_cas128/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# Rarer instruction forms, checked against written-out results. Loops stay loops
# (no `memset` call to link) and scalar code is not vectorised into the forms
# under test.
RARE_CFLAGS := $(CFLAGS) -fno-tree-loop-distribute-patterns -fno-tree-vectorize

$(OUT)/cpu_rare_int.exe: cpu_rare_int/main.c | $(OUT)
	$(MINGW_CC) $(RARE_CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/cpu_rare_sys.exe: cpu_rare_sys/main.c | $(OUT)
	$(MINGW_CC) $(RARE_CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/cpu_rare_x87.exe: cpu_rare_x87/main.c | $(OUT)
	$(MINGW_CC) $(RARE_CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/cpu_rare_simd.exe: cpu_rare_simd/main.c | $(OUT)
	$(MINGW_CC) $(RARE_CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# A worker dies on an invalid access while the primary exits 0 (the false green
# `trace.rs` now reports as a RuntimeStop).
# Thread-stack churn: 500 create/join cycles of 8 MiB stacks in waves of 16,
# each thread diving ~6 MiB deep and checking GetCurrentThreadStackLimits.
$(OUT)/stack_churn.exe: stack_churn/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/mt_worker_fault.exe: mt_worker_fault/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# A worker terminates the process it belongs to: the call must not return, and
# the session's exit code is the one the worker passed.
$(OUT)/terminate_self.exe: terminate_self/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# REP MOVS/STOS length sweep.
$(OUT)/rep_lengths.exe: rep_lengths/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# Self-modifying code that straddles a 4 KiB boundary.
$(OUT)/cross_page_smc.exe: cross_page_smc/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# MSVC strncpy-core SIB-addressed byte loop (Doom Retro corruption repro).
$(OUT)/sib_copy.exe: sib_copy/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"


# ---- C++ exception tests (GCC-compiled, full CRT) ----
cpp_exes: $(OUT)/cpp_throw.exe $(OUT)/cpp_dtor.exe $(OUT)/cpp_multi_catch.exe $(OUT)/cpp_types.exe $(OUT)/cpp_threads.exe

SEH_CXXFLAGS := -static -O2

$(OUT)/cpp_throw.exe: seh/cpp_exceptions/cpp_throw/main.cpp | $(OUT)
	$(MINGW_CXX) $(SEH_CXXFLAGS) -o $@ $<
	@echo "built $@"

$(OUT)/cpp_dtor.exe: seh/cpp_exceptions/cpp_dtor/main.cpp | $(OUT)
	$(MINGW_CXX) $(SEH_CXXFLAGS) -o $@ $<
	@echo "built $@"

$(OUT)/cpp_multi_catch.exe: seh/cpp_exceptions/cpp_multi_catch/main.cpp | $(OUT)
	$(MINGW_CXX) $(SEH_CXXFLAGS) -o $@ $<
	@echo "built $@"

$(OUT)/cpp_types.exe: seh/cpp_exceptions/cpp_types/main.cpp | $(OUT)
	$(MINGW_CXX) $(SEH_CXXFLAGS) -o $@ $<
	@echo "built $@"

$(OUT)/cpp_threads.exe: seh/cpp_exceptions/cpp_threads/main.cpp | $(OUT)
	$(MINGW_CXX) $(SEH_CXXFLAGS) -o $@ $<
	@echo "built $@"

# ---- Interactive game tests ----
game_exes: $(OUT)/guess_price.exe

$(OUT)/guess_price.exe: guess_price/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# ---- Interactive full-CRT games (snake) ----
interactive_exes: $(OUT)/snake.exe

$(OUT)/snake.exe: interactive/snake.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

# ---- DLL loader tests ----
DLL_CFLAGS   := -O2 -shared
DLL_EXE_CFLAGS := -O2 -ffreestanding -fno-stack-protector -fno-asynchronous-unwind-tables
DLL_EXE_LDFLAGS := -nostdlib -Wl,--subsystem,console -Wl,--entry,entry

DLL_BASIC_OBJS    := $(OUT)/dll_basic_funcs.dll
DLL_ORDINAL_OBJS  := $(OUT)/dll_ordinal_funcs.dll
DLL_MATH_OBJS     := $(OUT)/dll_math_funcs.dll
DLL_STATIC_OBJS   := $(OUT)/dll_static_import_funcs.dll $(OUT)/libstatic_import_funcs.a

DLL_TEST_EXES := \
  $(OUT)/dll_basic.exe \
  $(OUT)/dll_not_found.exe \
  $(OUT)/dll_ordinal.exe \
  $(OUT)/dll_refcount.exe \
  $(OUT)/dll_multi_dll.exe \
  $(OUT)/dll_static_import.exe \
  $(OUT)/dll_runtime_crt.exe \
  $(OUT)/dll_lifecycle.exe \
  $(OUT)/dll_lifecycle_worker.exe \
  $(OUT)/dll_pthread_notify.exe \
  $(OUT)/mt_worker_exit.exe \
  $(OUT)/mt_worker_exit_wait.exe

dll_tests: $(DLL_BASIC_OBJS) $(DLL_ORDINAL_OBJS) $(DLL_MATH_OBJS) $(DLL_STATIC_OBJS) $(DLL_TEST_EXES)

$(OUT)/dll_basic_funcs.dll: dll_tests/basic/dll.c | $(OUT)
	$(MINGW_CC) $(DLL_CFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/dll_ordinal_funcs.dll: dll_tests/ordinal/dll.c | $(OUT)
	$(MINGW_CC) $(DLL_CFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/dll_math_funcs.dll: dll_tests/refcount/dll.c | $(OUT)
	$(MINGW_CC) $(DLL_CFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/dll_basic.exe: dll_tests/basic/main.c $(OUT)/dll_basic_funcs.dll | $(OUT)
	$(MINGW_CC) $(DLL_EXE_CFLAGS) $(DLL_EXE_LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/dll_not_found.exe: dll_tests/not_found/main.c | $(OUT)
	$(MINGW_CC) $(DLL_EXE_CFLAGS) $(DLL_EXE_LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/dll_ordinal.exe: dll_tests/ordinal/main.c $(OUT)/dll_ordinal_funcs.dll | $(OUT)
	$(MINGW_CC) $(DLL_EXE_CFLAGS) $(DLL_EXE_LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/dll_refcount.exe: dll_tests/refcount/main.c $(OUT)/dll_math_funcs.dll | $(OUT)
	$(MINGW_CC) $(DLL_EXE_CFLAGS) $(DLL_EXE_LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/dll_multi_dll.exe: dll_tests/multi_dll/main.c $(OUT)/dll_basic_funcs.dll $(OUT)/dll_math_funcs.dll | $(OUT)
	$(MINGW_CC) $(DLL_EXE_CFLAGS) $(DLL_EXE_LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/dll_crt_funcs.dll: dll_tests/runtime_crt/dll.c | $(OUT)
	$(MINGW_CC) $(DLL_CFLAGS) -o $@ $<
	@echo "built $@"

$(OUT)/dll_runtime_crt.exe: dll_tests/runtime_crt/main.c $(OUT)/dll_crt_funcs.dll | $(OUT)
	$(MINGW_CC) $(DLL_EXE_CFLAGS) $(DLL_EXE_LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/dll_notify_funcs.dll: dll_tests/lifecycle/dll.c | $(OUT)
	$(MINGW_CC) $(DLL_CFLAGS) -nostdlib -Wl,--entry,DllMain -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/dll_quiet_funcs.dll: dll_tests/lifecycle/dll.c | $(OUT)
	$(MINGW_CC) $(DLL_CFLAGS) -DQUIET -nostdlib -Wl,--entry,DllMain -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/dll_refuses_funcs.dll: dll_tests/lifecycle/dll.c | $(OUT)
	$(MINGW_CC) $(DLL_CFLAGS) -DFAILS -nostdlib -Wl,--entry,DllMain -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/dll_exits_funcs.dll: dll_tests/lifecycle/dll.c | $(OUT)
	$(MINGW_CC) $(DLL_CFLAGS) -DEXITS -nostdlib -Wl,--entry,DllMain -o $@ $< -lkernel32
	@echo "built $@"

LIFECYCLE_DLLS := $(addprefix $(OUT)/dll_,$(addsuffix _funcs.dll,notify quiet refuses exits crt))

$(OUT)/dll_lifecycle.exe: dll_tests/lifecycle/main.c $(LIFECYCLE_DLLS) | $(OUT)
	$(MINGW_CC) $(DLL_EXE_CFLAGS) $(DLL_EXE_LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/dll_lifecycle_worker.exe: dll_tests/lifecycle/main.c $(LIFECYCLE_DLLS) | $(OUT)
	$(MINGW_CC) $(DLL_EXE_CFLAGS) -DWORKER_EXITS $(DLL_EXE_LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/dll_pthread_notify.exe: dll_tests/pthread_notify/main.c $(OUT)/dll_notify_funcs.dll | $(OUT)
	$(MINGW_CC) $(DLL_EXE_CFLAGS) $(DLL_EXE_LDFLAGS) -o $@ $< -Wl,-Bdynamic -lpthread -lkernel32
	@echo "built $@"

# A worker's ExitProcess ends the process with its code, whatever the main
# thread is doing.
MT_EXIT_CFLAGS := -O2 -ffreestanding -fno-stack-protector -fno-asynchronous-unwind-tables -nostdlib -Wl,--subsystem,console -Wl,--entry,entry

$(OUT)/mt_worker_exit.exe: mt_worker_exit/main.c | $(OUT)
	$(MINGW_CC) $(MT_EXIT_CFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/mt_worker_exit_wait.exe: mt_worker_exit/main.c | $(OUT)
	$(MINGW_CC) $(MT_EXIT_CFLAGS) -DWAITS -o $@ $< -lkernel32
	@echo "built $@"

# Static-import test: the exe links an import lib (dlltool from a .def), so its
# IAT statically imports `add` — resolved by WIE's pass-2 guest-DLL loader at
# process init, with no LoadLibrary/GetProcAddress in guest code. The DLL entry
# is DllMain itself (not the mingw CRT startup), so the DllMain(PROCESS_ATTACH)
# phase exercises the handler without needing UCRT onexit-table exports.
$(OUT)/dll_static_import_funcs.dll: dll_tests/static_import/dll.c | $(OUT)
	$(MINGW_CC) $(DLL_CFLAGS) -Wl,--entry,DllMain -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/libstatic_import_funcs.a: dll_tests/static_import/static_import.def | $(OUT)
	$(DLLTOOL) -d $< -l $@ -D dll_static_import_funcs.dll
	@echo "built $@"

$(OUT)/dll_static_import.exe: dll_tests/static_import/main.c $(OUT)/libstatic_import_funcs.a $(OUT)/dll_static_import_funcs.dll | $(OUT)
	$(MINGW_CC) $(DLL_EXE_CFLAGS) $(DLL_EXE_LDFLAGS) -o $@ $< $(OUT)/libstatic_import_funcs.a -lkernel32
	@echo "built $@"


ucrt_coverage: $(OUT)/ucrt_coverage.exe

$(OUT)/ucrt_coverage.exe: ucrt_coverage/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

gui_d3d9_bench: $(OUT)/gui_d3d9_bench.exe

gui_exes: $(OUT)/gui_blit.exe $(OUT)/gui_menu.exe $(OUT)/gui_text.exe $(OUT)/gui_control.exe $(OUT)/gui_edit.exe $(OUT)/gui_dialog.exe $(OUT)/gui_d3d9.exe $(OUT)/gui_d3d9_tex.exe $(OUT)/gui_d3d9_depth.exe $(OUT)/gui_d3d9_shader.exe $(OUT)/gui_demo.exe $(OUT)/gui_paint_spin.exe

GUI_CFLAGS   := -O1 -ffreestanding -fno-stack-protector -fno-asynchronous-unwind-tables
GUI_LDFLAGS  := -nostdlib -Wl,--subsystem,windows -Wl,--entry,entry
GUI_LIBS     := -lkernel32 -luser32 -lgdi32

$(OUT)/gui_blit_res.o: gui_blit/dialog.rc | $(OUT)
	$(WINDRES) gui_blit/dialog.rc -o $@
	@echo "built $@"

$(OUT)/gui_blit.exe: gui_blit/main.c $(OUT)/gui_blit_res.o | $(OUT)
	$(MINGW_CC) $(GUI_CFLAGS) $(GUI_LDFLAGS) -o $@ gui_blit/main.c $(OUT)/gui_blit_res.o $(GUI_LIBS)
	@echo "built $@"

$(OUT)/gui_menu.exe: gui_menu/main.c | $(OUT)
	$(MINGW_CC) $(GUI_CFLAGS) $(GUI_LDFLAGS) -o $@ $< $(GUI_LIBS)
	@echo "built $@"

$(OUT)/gui_text.exe: gui_text/main.c | $(OUT)
	$(MINGW_CC) $(GUI_CFLAGS) $(GUI_LDFLAGS) -o $@ $< $(GUI_LIBS)
	@echo "built $@"

$(OUT)/gui_control.exe: gui_control/main.c | $(OUT)
	$(MINGW_CC) $(GUI_CFLAGS) $(GUI_LDFLAGS) -o $@ $< $(GUI_LIBS)
	@echo "built $@"

$(OUT)/gui_edit.exe: gui_edit/main.c | $(OUT)
	$(MINGW_CC) $(GUI_CFLAGS) $(GUI_LDFLAGS) -o $@ $< $(GUI_LIBS)
	@echo "built $@"

$(OUT)/gui_dialog_res.o: gui_dialog/dialog.rc | $(OUT)
	$(WINDRES) gui_dialog/dialog.rc -o $@
	@echo "built $@"

$(OUT)/gui_dialog.exe: gui_dialog/main.c $(OUT)/gui_dialog_res.o | $(OUT)
	$(MINGW_CC) $(GUI_CFLAGS) $(GUI_LDFLAGS) -o $@ gui_dialog/main.c $(OUT)/gui_dialog_res.o $(GUI_LIBS)
	@echo "built $@"

$(OUT)/gui_demo_res.o: gui_demo/dialog.rc | $(OUT)
	$(WINDRES) gui_demo/dialog.rc -o $@
	@echo "built $@"

$(OUT)/gui_demo.exe: gui_demo/main.c $(OUT)/gui_demo_res.o | $(OUT)
	$(MINGW_CC) $(GUI_CFLAGS) $(GUI_LDFLAGS) -o $@ gui_demo/main.c $(OUT)/gui_demo_res.o $(GUI_LIBS)
	@echo "built $@"

$(OUT)/gui_paint_spin.exe: gui_paint_spin/main.c | $(OUT)
	$(MINGW_CC) $(GUI_CFLAGS) $(GUI_LDFLAGS) -o $@ $< $(GUI_LIBS)
	@echo "built $@"

$(OUT)/gui_d3d9.exe: gui_d3d9/main.c | $(OUT)
	$(MINGW_CC) $(GUI_CFLAGS) $(GUI_LDFLAGS) -o $@ $< $(GUI_LIBS) -ld3d9
	@echo "built $@"

# Phase-3 GPU-path fixtures: fixed-function draws only (textured/blended/alpha-
# tested quads, and depth-tested triangles), so `WIE_D3D9=gpu` renders them
# entirely on the GPU instead of falling back for a shader draw.
$(OUT)/gui_d3d9_tex.exe: gui_d3d9_tex/main.c | $(OUT)
	$(MINGW_CC) $(GUI_CFLAGS) $(GUI_LDFLAGS) -o $@ $< $(GUI_LIBS) -ld3d9
	@echo "built $@"

$(OUT)/gui_d3d9_depth.exe: gui_d3d9_depth/main.c | $(OUT)
	$(MINGW_CC) $(GUI_CFLAGS) $(GUI_LDFLAGS) -o $@ $< $(GUI_LIBS) -ld3d9
	@echo "built $@"

# The programmable fixture: a vs_2_0 + three ps_2_0 shaders shipped as
# pre-assembled bytecode arrays (there is no d3dx/fxc for the mingw guests), so
# `WIE_D3D9=gpu` has to translate the bytecode to WGSL instead of falling back.
$(OUT)/gui_d3d9_shader.exe: gui_d3d9_shader/main.c | $(OUT)
	$(MINGW_CC) $(GUI_CFLAGS) $(GUI_LDFLAGS) -o $@ $< $(GUI_LIBS) -ld3d9
	@echo "built $@"

# Draw-throughput fixture: in `all` so it builds with everything else, but not a
# correctness oracle — it renders a window in a bare loop and asserts nothing, so
# the suite skips running it. Time it by hand:
#   make -C micro-exes gui_d3d9_bench
#   WIE_D3D9=gpu WIE_D3D9_BENCH_FRAMES=300 ./target/release/wie run \
#       --screenshot /tmp/b.bmp micro-exes/out/gui_d3d9_bench.exe
$(OUT)/gui_d3d9_bench.exe: gui_d3d9_bench/main.c | $(OUT)
	$(MINGW_CC) $(GUI_CFLAGS) $(GUI_LDFLAGS) -o $@ $< $(GUI_LIBS) -ld3d9
	@echo "built $@"

# Version API (version.dll): the RT_VERSION resource comes from windres.
$(OUT)/version_query_res.o: version_query/version.rc | $(OUT)
	$(WINDRES) version_query/version.rc -o $@
	@echo "built $@"

$(OUT)/version_query.exe: version_query/main.c $(OUT)/version_query_res.o | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ version_query/main.c $(OUT)/version_query_res.o -lkernel32 -lversion
	@echo "built $@"

# CryptoAPI CSP (ADVAPI32.dll): CryptAcquireContext / CryptGenRandom / hashing.
#
# `CryptAcquireContextA/W`, `CryptGenRandom` and the hash calls are advapi32.dll
# exports on Windows (Wine's crypt32.dll only forwards `CryptAcquireContextU`),
# so the micro imports them from advapi32 like any real program.
$(OUT)/crypt_hash.exe: crypt_hash/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -ladvapi32
	@echo "built $@"

# Setup API (SETUPAPI.dll + CFGMGR32.dll): empty device enumeration.
$(OUT)/setupapi_list.exe: setupapi_list/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lsetupapi
	@echo "built $@"

# Debug helpers (DBGHELP.dll + IMAGEHLP.dll): symbol init / failed lookup / cleanup.
$(OUT)/dbghelp_stub.exe: dbghelp_stub/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -ldbghelp
	@echo "built $@"

# MSIMG32 (gdi_alpha): AlphaBlend source-alpha compositing onto a DIB.
gdi_alpha: $(OUT)/gdi_alpha.exe

$(OUT)/gdi_alpha.exe: gdi_alpha/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lmsimg32 -lgdi32
	@echo "built $@"

# IMM32 (ime_noop): every IME API returns the benign "no IME" value.
ime_noop: $(OUT)/ime_noop.exe

$(OUT)/ime_noop.exe: ime_noop/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -limm32
	@echo "built $@"

# WS2_32 (ws2_echo): single-process loopback TCP echo through the real
# Winsock handlers (crates/wie-winapi/src/ws2_32.rs).
ws2_echo: $(OUT)/ws2_echo.exe

$(OUT)/ws2_echo.exe: ws2_echo/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lws2_32
	@echo "built $@"

# WS2_32 HTTP (http_get): real HTTP/1.1 GET against example.com through the
# host resolver + Winsock handlers.
http_get: $(OUT)/http_get.exe

$(OUT)/http_get.exe: http_get/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lws2_32
	@echo "built $@"

# WS2_32 TLS (tls_hello): a Chromium-shaped TLS handshake (TCPSocketWin):
# FIONBIO socket, WSAEventSelect(FD_CONNECT) connect, then the one-time
# WSAEventSelect(FD_READ|FD_CLOSE) + plain recv read loop, sending a real
# ClientHello for example.com and requiring a ServerHello back.
tls_hello: $(OUT)/tls_hello.exe

$(OUT)/tls_hello.exe: tls_hello/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lws2_32 -lkernel32
	@echo "built $@"

# WS2_32 (ws2_addr_sort): WSAIoctl(SIO_ADDRESS_LIST_SORT) in place, as
# Chromium's DNS address sorter issues it.
ws2_addr_sort: $(OUT)/ws2_addr_sort.exe

$(OUT)/ws2_addr_sort.exe: ws2_addr_sort/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lws2_32
	@echo "built $@"

# KERNEL32 (exit_flush): a child that ends with a mapped view and a buffered
# handle still open must leave both writes on disk. Re-spawns itself from
# `C:\exit_flush.exe`, so the suite stages it into a bottle.
exit_flush: $(OUT)/exit_flush.exe

$(OUT)/exit_flush.exe: exit_flush/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# KERNEL32 (backup_write_coherence): a BackupWrite restore's stream data, not
# its WIN32_STREAM_ID header, lands at the file pointer and is seen by a
# second handle on the same file.
backup_write_coherence: $(OUT)/backup_write_coherence.exe

$(OUT)/backup_write_coherence.exe: backup_write_coherence/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# KERNEL32 (rename_coherence): handles left open across a rename follow the
# file to its new name — MoveFileExW and SetFileInformationByHandle(FileRenameInfo)
# both — so a sibling sees the writes, reports the new name and its flush lands
# there instead of resurrecting the old one.
rename_coherence: $(OUT)/rename_coherence.exe

$(OUT)/rename_coherence.exe: rename_coherence/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# WS2_32 (udp_peek): MSG_PEEK on a datagram socket (recvfrom and WSARecvFrom)
# leaves the datagram queued; a non-blocking socket stays non-blocking after a
# select() probe.
udp_peek: $(OUT)/udp_peek.exe

$(OUT)/udp_peek.exe: udp_peek/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lws2_32
	@echo "built $@"

clean:
	rm -rf $(OUT)

# OLE32/OLEAUT32 (ole_com): CoCreateGuid + SafeArray round-trip through the
# COM class table.
ole_com: $(OUT)/ole_com.exe

$(OUT)/ole_com.exe: ole_com/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lole32 -loleaut32
	@echo "built $@"

# SHELL32 (shell_folders): SHGetFileInfo / SHGetSpecialFolderPath / CSIDLs.
shell_folders: $(OUT)/shell_folders.exe

$(OUT)/shell_folders.exe: shell_folders/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lshell32
	@echo "built $@"

# ADVAPI32 (reg_roundtrip): RegCreateKeyEx/SetValue/Query/Delete/Flush.
reg_roundtrip: $(OUT)/reg_roundtrip.exe

$(OUT)/reg_roundtrip.exe: reg_roundtrip/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -ladvapi32
	@echo "built $@"

# USER32 (user32_enum): EnumWindows/FindWindow/caret/drawicon.
user32_enum: $(OUT)/user32_enum.exe

$(OUT)/user32_enum.exe: user32_enum/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -luser32
	@echo "built $@"

# USER32 (user32_char): CharUpperW/CharPrevExA/wsprintfW + trivial no-ops.
user32_char: $(OUT)/user32_char.exe

$(OUT)/user32_char.exe: user32_char/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -luser32
	@echo "built $@"

# USER32, GDI32, registry and loader answers that desktop programs depend on.
desktop_details: $(OUT)/desktop_details.exe

$(OUT)/desktop_details.exe: desktop_details/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -luser32 -lgdi32 -ladvapi32
	@echo "built $@"

# GDI32 (gdi_regions): GetDIBits/SetDIBits + region ops.
gdi_regions: $(OUT)/gdi_regions.exe

$(OUT)/gdi_regions.exe: gdi_regions/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lgdi32
	@echo "built $@"

# COMCTL32 (comctl_toolbar): ImageList rest + toolbar.
comctl_toolbar: $(OUT)/comctl_toolbar.exe

$(OUT)/comctl_toolbar.exe: comctl_toolbar/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lcomctl32
	@echo "built $@"

# WINMM (winmm_audio): waveOut stubs + timeSetEvent.
winmm_audio: $(OUT)/winmm_audio.exe

$(OUT)/winmm_audio.exe: winmm_audio/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lwinmm
	@echo "built $@"

# msvcrt/ucrt gaps (msvcrt_gaps): fgetwc/getc/vfprintf via injected stdin.
msvcrt_gaps: $(OUT)/msvcrt_gaps.exe

$(OUT)/msvcrt_gaps.exe: msvcrt_gaps/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

# WININET (wininet_http): InternetOpenUrlW -> InternetReadFile against example.com.
wininet_http: $(OUT)/wininet_http.exe

$(OUT)/wininet_http.exe: wininet_http/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lwininet
	@echo "built $@"

# OPENGL32 (gl_quad): WGL context + fixed-function triangle + swap (GUI).
gl_quad: $(OUT)/gl_quad.exe

$(OUT)/gl_quad.exe: gl_quad/main.c | $(OUT)
	$(MINGW_CC) $(GUI_CFLAGS) $(GUI_LDFLAGS) -o $@ $< $(GUI_LIBS) -lopengl32
	@echo "built $@"

# OPENGL32 (gl_core): a 3.3 core context, its draws read back.
gl_core: $(OUT)/gl_core.exe

$(OUT)/gl_core.exe: gl_core/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lopengl32 -lgdi32 -luser32
	@echo "built $@"

# KERNEL32 (dir_watch): FindFirstChangeNotificationW + WaitForSingleObject.
dir_watch: $(OUT)/dir_watch.exe

$(OUT)/dir_watch.exe: dir_watch/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

# OLE32 (ole_clip): OleSetClipboard/OleGetClipboard + IDataObject round-trip.
ole_clip: $(OUT)/ole_clip.exe

$(OUT)/ole_clip.exe: ole_clip/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lole32
	@echo "built $@"

# GDI32 (font_enum): EnumFontFamiliesExW over the host font database.
font_enum: $(OUT)/font_enum.exe

$(OUT)/font_enum.exe: font_enum/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lgdi32 -luser32
	@echo "built $@"

# KERNEL32 (child_proc): the child spawned by spawn_child. Verifies its own
# identity (pid == TEB.ClientId.UniqueProcess == PROCESS_BASIC_INFORMATION's
# UniqueProcessId) and publishes it for the parent, then exits 42.
# `-lntdll` for NtQueryInformationProcess: mingw's default libraries stop at
# kernel32/msvcrt.
child_proc: $(OUT)/child_proc.exe

$(OUT)/child_proc.exe: child_proc/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lntdll
	@echo "built $@"

# KERNEL32 (spawn_child): CreateProcessW -> WaitForSingleObject -> GetExitCodeProcess==42.
spawn_child: $(OUT)/spawn_child.exe

$(OUT)/spawn_child.exe: spawn_child/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lpsapi
	@echo "built $@"

# KERNEL32 (worker_spawn): a WORKER thread's CreateProcessW -> wait -> exit
# code 42, then the main thread joins the worker. Chromium spawns its children
# from worker threads.
worker_spawn: $(OUT)/worker_spawn.exe

$(OUT)/worker_spawn.exe: worker_spawn/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

# KERNEL32 (mbwc_lasterror): failed MultiByteToWideChar must publish
# ERROR_INSUFFICIENT_BUFFER for a following GetLastError (fast-sync tail).
mbwc_lasterror: $(OUT)/mbwc_lasterror.exe

$(OUT)/mbwc_lasterror.exe: mbwc_lasterror/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# ADVAPI32 IsTextUnicode (istextunicode): exercises the handler against
# UTF-16LE, ASCII and BOM buffers. CRT-linked console program; the test
# crates/wie-runtime/tests/micro_istextunicode.rs depends on this PE, and the
# "missing fixture is a failure" rule means an unbuildable target is a red
# test rather than a silent skip.
$(OUT)/istextunicode.exe: istextunicode/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -ladvapi32
	@echo "built $@"

# WINE PRIMORDIAL DLLs (wine_primordial_dlls): LoadLibraryA over the 54
# Tier 1 + Tier 2 Wine 11.0 guest DLLs plus one real exported call per
# representative library. Every export is reached through GetProcAddress,
# so there is nothing to link: the micro imports only kernel32 (loader,
# GetLastError, GetCurrentProcess) and msvcrt (printf, memset, strcmp).
$(OUT)/wine_primordial_dlls.exe: wine_primordial_dlls/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

$(OUT)/wine_wave3_dlls.exe: wine_wave3_dlls/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"


# KERNEL32 + named pipes + IOCP (mojo_pipe): the browser<->child Mojo channel
# handshake. The parent creates an overlapped duplex named pipe, marks the
# client end inheritable, and spawns mojo_child.exe with
# PROC_THREAD_ATTRIBUTE_HANDLE_LIST plus the handle VALUE on the command line;
# both sides then read and write through their own IO completion ports. This is
# the shape content/child/child_thread_impl.cc depends on, and a child that
# cannot resolve the handle kills itself after its grace period.
mojo_pipe: $(OUT)/mojo_pipe.exe $(OUT)/mojo_child.exe

$(OUT)/mojo_pipe.exe: mojo_pipe/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

$(OUT)/mojo_child.exe: mojo_pipe/child.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

# The same handshake, freestanding: no CRT, no guest heap, no printf, so it can
# be run while the CRT heap is under repair and still prove the pipe, the
# inheritance and the completion port.
$(OUT)/mojo_pipe_fs.exe: mojo_pipe/freestanding.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/mojo_child_fs.exe: mojo_pipe/child_freestanding.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# Cross-process DuplicateHandle, freestanding: the parent duplicates an event
# and a section INTO the child (a process handle from CreateProcess) and the
# child pulls an event OUT of the parent's table (OpenProcess(ppid)). The CRT
# variant does not exist on purpose — this pair is the one that has to be
# verifiable while the guest heap is under repair.
xproc_dup: $(OUT)/xproc_dup_fs.exe $(OUT)/xproc_dup_child_fs.exe

$(OUT)/xproc_dup_fs.exe: xproc_dup/freestanding.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/xproc_dup_child_fs.exe: xproc_dup/child_freestanding.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# LIVE shared memory across processes, freestanding: both sides hold their view
# of one anonymous section open at the same time, so the parent's bytes have to
# reach the child's view without any unmap (and the child's have to reach the
# parent's). This is the shape Chromium's ipcz `NodeLinkMemory` depends on, and
# a section model that copies at map time fails it at step 43.
# Cross-process MEMORY, freestanding: the parent allocates a page in the child
# with `VirtualAllocEx`, fills it with `WriteProcessMemory`, and reads the
# child's answer back with `ReadProcessMemory` — the sandbox broker's exact
# sequence. The child's base travels over an inherited pipe because it is
# per-process; the child's own check is what proves the write did not land in
# the parent.
ntdll_syscall: $(OUT)/ntdll_syscall.exe

$(OUT)/ntdll_syscall.exe: ntdll_syscall/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

xproc_mem: $(OUT)/xproc_mem_fs.exe $(OUT)/xproc_mem_child_fs.exe

$(OUT)/xproc_mem_fs.exe: xproc_mem/freestanding.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/xproc_mem_child_fs.exe: xproc_mem/child_freestanding.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# `CREATE_SUSPENDED`, freestanding: the child is fully created (image, PEB/TEB,
# `PROCESS_INFORMATION`) and executes NOTHING until `ResumeThread` on its thread
# handle; a `TerminateProcess` before that must kill it without it ever running.
# The first variant fills a page in the child with `VirtualAllocEx` +
# `WriteProcessMemory` while it is suspended and checks the value comes back as
# its exit code; the second kills it suspended and checks the sentinel file the
# child writes first was never created. Chromium's sandbox creates every child
# this way, and a child that started on its own was the orphan process a failed
# launch left behind (each still burning a vCPU).
suspended_spawn: $(OUT)/suspended_spawn_fs.exe $(OUT)/suspended_spawn_child_fs.exe

$(OUT)/suspended_spawn_fs.exe: suspended_spawn/freestanding.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/suspended_spawn_child_fs.exe: suspended_spawn/child_freestanding.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

xproc_share: $(OUT)/xproc_share_fs.exe $(OUT)/xproc_share_child_fs.exe

$(OUT)/xproc_share_fs.exe: xproc_share/freestanding.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

$(OUT)/xproc_share_child_fs.exe: xproc_share/child_freestanding.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# KERNEL32 threadpool waits + WS2_32 connect (tp_wait_connect): the shape
# `base::win::ObjectWatcher` uses on a Winsock connect event —
# WSAEventSelect(FD_CONNECT) + a pended non-blocking connect, then
# RegisterWaitForSingleObject on the event the connect signals. Also covers
# WT_EXECUTEONLYONCE vs re-arming, an auto-reset target, an event signalled
# before the registration exists, and CreateThreadpoolWait/SetThreadpoolWait.
tp_wait_connect: $(OUT)/tp_wait_connect.exe

$(OUT)/tp_wait_connect.exe: tp_wait_connect/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32 -lws2_32
	@echo "built $@"

# CRT-linked threadpool wait (tp_wait_crt): the callback thread starts through
# the DLL thread-attach call table and must still receive its context in RDX.
tp_wait_crt: $(OUT)/tp_wait_crt.exe

$(OUT)/tp_wait_crt.exe: tp_wait_crt/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

# GetProcAddress on the main exe's own exports (exe_exports): how node addons
# resolve `napi_*` through their delay-load hook.
exe_exports: $(OUT)/exe_exports.exe

$(OUT)/exe_exports.exe: exe_exports/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# Overlapped ConnectNamedPipe on a completion-port handle (pipe_connect_overlapped):
# libuv's pipe-server accept, which must not block the caller.
pipe_connect_overlapped: $(OUT)/pipe_connect_overlapped.exe

$(OUT)/pipe_connect_overlapped.exe: pipe_connect_overlapped/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# GetFileInformationByHandleEx's basic/standard/name/attribute-tag classes
# (file_info_ex): what Chromium and libuv's fs workers ask for.
file_info_ex: $(OUT)/file_info_ex.exe

$(OUT)/file_info_ex.exe: file_info_ex/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# AVX masked tail stores (vmaskmov_tail): enabled lanes end at a guard page,
# so touching a disabled lane faults. Skia's tail loops store this way.
vmaskmov_tail: $(OUT)/vmaskmov_tail.exe

$(OUT)/vmaskmov_tail.exe: vmaskmov_tail/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# CoCreateInstance(MMDeviceEnumerator) through Wine combase (com_mmdevice):
# Chromium's Core Audio device enumerator.
com_mmdevice: $(OUT)/com_mmdevice.exe

$(OUT)/com_mmdevice.exe: com_mmdevice/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lole32
	@echo "built $@"

# More guest threads than vCPUs (vcpu_yield): parked threads lend their vCPU
# to starved ones and keep callee-saved register state across the swap.
vcpu_yield: $(OUT)/vcpu_yield.exe

$(OUT)/vcpu_yield.exe: vcpu_yield/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# The ID3D11VideoDevice ladder (d3d11_video_device): Chromium's
# DirectComposition support As()es the device for ID3D11VideoDevice(1) and then
# probes the video processor; every step must be S_OK with no support.
d3d11_video_device: $(OUT)/d3d11_video_device.exe

$(OUT)/d3d11_video_device.exe: d3d11_video_device/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -ld3d11
	@echo "built $@"

# vscode native-keymap's ITfThreadMgr + ITfSource::AdviseSink through Wine
# combase and msctf (com_tf_threadmgr).
com_tf_threadmgr: $(OUT)/com_tf_threadmgr.exe

$(OUT)/com_tf_threadmgr.exe: com_tf_threadmgr/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lole32 -luuid
	@echo "built $@"

# ws2_32!GetHostNameW looked up at run time (hostname_w): node's os.hostname().
hostname_w: $(OUT)/hostname_w.exe

$(OUT)/hostname_w.exe: hostname_w/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lws2_32 -lkernel32
	@echo "built $@"

# A function rewritten by one thread while another calls it (smc_two_threads):
# the vm backend must protect code pages before reading them, or a racing store
# leaves a stale translation running.
smc_two_threads: $(OUT)/smc_two_threads.exe

$(OUT)/smc_two_threads.exe: smc_two_threads/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# ExitProcess while a worker spins without API calls (exit_spinning_worker): the
# worker has to notice the exit at a slice boundary, or the join never returns.
exit_spinning_worker: $(OUT)/exit_spinning_worker.exe

$(OUT)/exit_spinning_worker.exe: exit_spinning_worker/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# One file through two handles and a mapped view (file_coherence): Chromium's
# disk cache needs every write visible through every window, and the view's
# changes on disk after FlushViewOfFile / UnmapViewOfFile.
file_coherence: $(OUT)/file_coherence.exe

$(OUT)/file_coherence.exe: file_coherence/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# Chromium disk_cache BlockFiles::Init sequence (blockfile_seq): create
# data_0..3 (CREATE_ALWAYS + 8192-byte overlapped header write), then open
# each (async + sync handles, IOCP registration, 8192-byte section + view +
# sync read) with every handle left open — the shape MappedFile::Init needs.
blockfile_seq: $(OUT)/blockfile_seq.exe

$(OUT)/blockfile_seq.exe: blockfile_seq/main.c | $(OUT)
	$(MINGW_CC) $(CFLAGS) $(LDFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# The primary thread lends its vCPU while parked (vcpu_primary_lend): a hog
# child holds one vCPU, so the parent's workers need the primary's.
vcpu_primary_lend: $(OUT)/vcpu_primary_lend.exe

$(OUT)/vcpu_primary_lend.exe: vcpu_primary_lend/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lkernel32
	@echo "built $@"

# CreateTimerQueueTimer: one-shot, periodic, changed and deleted timers.
timer_queue: $(OUT)/timer_queue.exe

$(OUT)/timer_queue.exe: timer_queue/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

# A child process uses the file handle its parent opened as inheritable.
inherit_file: $(OUT)/inherit_file.exe

$(OUT)/inherit_file.exe: inherit_file/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

# Ctrl+C in the host terminal runs the handlers of SetConsoleCtrlHandler.
ctrl_c: $(OUT)/ctrl_c.exe

$(OUT)/ctrl_c.exe: ctrl_c/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

# A vectored handler repairs access violations raised on a worker thread.
mt_worker_handler: $(OUT)/mt_worker_handler.exe

$(OUT)/mt_worker_handler.exe: mt_worker_handler/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $<
	@echo "built $@"

# ShellExecute gives a web address to the program registered for its scheme.
shell_open_url: $(OUT)/shell_open_url.exe

$(OUT)/shell_open_url.exe: shell_open_url/main.c | $(OUT)
	$(MINGW_CC) $(CRT_CFLAGS) -o $@ $< -lshell32 -lole32
	@echo "built $@"
