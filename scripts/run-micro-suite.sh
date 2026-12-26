#!/usr/bin/env bash
# Run micro-EXE test gates by category. Exit non-zero on first failure.
# Usage: ./run-micro-suite.sh [category] [--matrix] [--short] [--debug] [-j N]
#        ./run-micro-suite.sh exe <name> [-- args...]   # one guest only
#   category: all (default), cpp_exes, seh_exes, dll_tests, console_tests,
#             pthread_tests, exe
#   exe <name>: run a single guest from micro-exes/out (e.g. `exe long_loop`,
#             `exe mt_contention 4 512 ff` — trailing words are passed
#             straight to `wie run`). This is the same run_one() choke point
#             the categories use, so a single-exe run is exactly what the
#             category run would have done for that exe, minus staging
#             special-cases (dll_* still get --app-dir).
#   --matrix: additionally repeat the chosen category under the interpreter
#             backend (WIE_CPU=iced) as well as the default `vm` one. Use
#             when touching a lowering, memory access or CPU dispatch.
#   --short:  opt every fixture that supports it into its short work budget
#             by exporting WIE_SHORT=1 into the GUEST environment (via
#             WIE_GUEST_ENV). Fixtures that do not implement it ignore it,
#             so this is safe for a whole category; the pass/fail rule and
#             the assertions are unchanged. Env equivalent: WIE_SUITE_SHORT=1.
#   --debug:  use/build target/debug/wie instead of target/release/wie (avoids
#             fat-LTO release rebuilds during inner-loop development).
#   -j N:     run `all` exes with up to N parallel workers, each in an isolated
#             temp bottle (default: CPU count; env WIE_SUITE_JOBS; -j 1 for
#             sequential output).
#
# The `all` category is DATA-DRIVEN: it runs every *.exe in micro-exes/out/
# applying per-exe overrides from the tables below. A new micro exe is
# therefore covered automatically — no list editing required.
#
# WIE_SKIP_LONG_LOOP=1 skips long_loop.exe (needed under WIE_CPU=iced, where
# its 100M-iteration loop exceeds the slice budget). Note `--short` achieves
# the same wall-time relief without dropping the exe from the sweep.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CLI="${CLI:-}"
BUILD_PROFILE="release"
# Empty means the emulator's own default backend.
CPU="${WIE_CPU:-}"
DEFAULT_JOBS="$(sysctl -n hw.ncpu 2>/dev/null || nproc 2>/dev/null || echo 4)"
JOBS="${WIE_SUITE_JOBS:-$DEFAULT_JOBS}"

usage() { sed -n '2,33p' "$0"; }

CATEGORY="all"
MATRIX=0
SHORT=0
POS=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --matrix) MATRIX=1 ;;
    --short) SHORT=1 ;;
    --debug) BUILD_PROFILE="debug" ;;
    -j|--jobs)
      if [[ $# -lt 2 || ! "$2" =~ ^[1-9][0-9]*$ ]]; then
        echo "run-micro-suite: $1 requires a positive integer" >&2
        exit 2
      fi
      JOBS="$2"
      shift
      ;;
    -j[1-9]*)
      JOBS="${1#-j}"
      if [[ ! "$JOBS" =~ ^[1-9][0-9]*$ ]]; then
        echo "run-micro-suite: -j requires a positive integer" >&2
        exit 2
      fi
      ;;
    -h|--help) usage; exit 0 ;;
    -*) echo "run-micro-suite: unknown option: $1" >&2; usage >&2; exit 2 ;;
    *) POS+=("$1") ;;
  esac
  shift
done

if [[ -z "$CLI" ]]; then
  CLI="$ROOT/target/$BUILD_PROFILE/wie"
fi

CATEGORY="${POS[0]:-all}"
ONLY_EXE=""
EXE_ARGS=()
if [[ "$CATEGORY" == "exe" ]]; then
  ONLY_EXE="${POS[1]:-}"
  if [[ -z "$ONLY_EXE" ]]; then
    echo "run-micro-suite: 'exe' needs a guest name, e.g. 'exe long_loop'" >&2
    echo "available:" >&2
    ls -1 "$ROOT/micro-exes/out"/*.exe 2>/dev/null | sed 's|.*/|  |; s|\.exe$||' >&2 || true
    exit 2
  fi
  ONLY_EXE="${ONLY_EXE%.exe}"
  EXE_ARGS=()
  if [[ "${#POS[@]}" -gt 2 ]]; then
    EXE_ARGS=("${POS[@]:2}")
  fi
elif [[ "${#POS[@]}" -gt 1 ]]; then
  echo "run-micro-suite: unexpected extra arguments: ${POS[*]:1}" >&2
  usage >&2
  exit 2
fi
case "$CATEGORY" in
  all|exe|cpp_exes|seh_exes|dll_tests|console_tests|pthread_tests) ;;
  *)
    echo "run-micro-suite: unknown category: $CATEGORY" >&2
    usage >&2
    exit 2
    ;;
esac

# Short mode is a GUEST-environment switch, so it travels through
# WIE_GUEST_ENV (the runtime's injection hook) rather than the host env —
# the guest env does not inherit the host's. Exported once, before run_suite,
# so the --matrix re-invocations cannot append it twice.
if [[ "$SHORT" == 1 || -n "${WIE_SUITE_SHORT:-}" ]]; then
  case "${WIE_GUEST_ENV:-}" in
    *WIE_SHORT=1*) : ;;
    "") export WIE_GUEST_ENV="WIE_SHORT=1" ;;
    *) export WIE_GUEST_ENV="WIE_SHORT=1;${WIE_GUEST_ENV}" ;;
  esac
fi

# shell_open_url.exe opens web addresses: log them, leave the browser alone.
export WIE_MAIL="${WIE_MAIL:-capture}"

# The per-run summary (path, events, exit) is a `wie::commands::run`-target
# debug log; show it by default so the suite reports what each exe did.
# (Note: EnvFilter matches string prefixes, so `wie` alone would also enable
# `wie_cpu`/`wiegui`/`wie_runtime` — the full target path keeps the noise out.)
export RUST_LOG="${RUST_LOG:-wie::commands::run=debug}"

# Run against the checkout's Wine DLLs (`./scripts/fetch.sh wine`) when they are
# there, so the suite never downloads into the per-user cache mid-run.
if [[ -z "${WIE_GUEST_DLLS:-}" && -f "$ROOT/guest-dlls/wine/ucrtbase.dll" ]]; then
  export WIE_GUEST_DLLS="$ROOT/guest-dlls/wine"
fi

if [[ ! -x "$CLI" ]]; then
  if [[ "$BUILD_PROFILE" == "debug" ]]; then
    echo "building wie (debug)…"
    cargo build -p wie-cli --manifest-path "$ROOT/Cargo.toml"
  else
    echo "building wie (release)…"
    cargo build -p wie-cli --release --manifest-path "$ROOT/Cargo.toml"
  fi
fi

run_suite() {
  local cpu="${WIE_SUITE_CPU:-$CPU}"
  if [[ -n "$cpu" ]]; then export WIE_CPU="$cpu"; else unset WIE_CPU; fi
  echo "=== micro-suite: ${CATEGORY} (WIE_CPU=${cpu:-default}) ==="

  run_one() {
    local pe="$1"
    shift
    echo "--- run ${pe##*/} $* ---"
    "$CLI" run "$pe" "$@"
  }

  run_bottle_n2() {
    local pe="$1"
    local root="$2"
    shift 2
    run_one "$pe" --root "$root" "$@"
  }

  # Build only what the chosen category runs. Most categories have a phony
  # Makefile target of the same name; the two that do not map to their exe
  # list here. Without this mapping `run-micro-suite.sh console_tests` died in
  # make with "No rule to make target `console_tests'" before running a single
  # guest, even though the category is documented in the usage header.
  # (seh_exes is deliberately NOT mapped: micro-exes/seh/ holds only
  # cpp_exceptions/, so neither seh_access_violation.exe nor seh_div_zero.exe
  # has a source or a build rule. The category is dead in the Makefile and
  # fails here exactly as it did before; reviving it needs new fixtures.)
  local -a build_targets
  case "$CATEGORY" in
    console_tests) build_targets=("out/console_cells.exe") ;;
    pthread_tests) build_targets=("out/pt_basic.exe" "out/pt_cond.exe" "out/iocp_park.exe") ;;
    exe)
      # The file rule if the Makefile has one, else the phony alias
      # (e.g. `exe gl_quad` -> out/gl_quad.exe, `exe dir_watch` -> phony).
      if ! make -C "$ROOT/micro-exes" "out/${ONLY_EXE}.exe" 2>/dev/null \
        && ! make -C "$ROOT/micro-exes" "${ONLY_EXE}" 2>/dev/null; then
        echo "run-micro-suite: no Makefile rule builds '${ONLY_EXE}' (tried" \
          "out/${ONLY_EXE}.exe and ${ONLY_EXE})" >&2
        exit 1
      fi
      build_targets=()
      ;;
    *) build_targets=("$CATEGORY") ;;
  esac
  if [[ "${#build_targets[@]}" -gt 0 ]]; then
    make -C "$ROOT/micro-exes" "${build_targets[@]}"
  fi

  OUT="$ROOT/micro-exes/out"

  # ---------------------------------------------------------------------------
  # Per-exe overrides for the data-driven `all` sweep.
  #
  # SKIP_EXES   — not runnable standalone; each entry documents why and where
  #               the behaviour is actually gated instead.
  # EXTRA_ARGS  — additional CLI args an exe needs under the suite.
  # ---------------------------------------------------------------------------
  SKIP_EXES=(
    # A worker dies on purpose, so `wie run` fails; gated in
    # crates/wie-runtime/tests/micro_worker_fault.rs.
    "mt_worker_fault.exe"
    # Interactive: block on stdin waiting for keys; nothing to assert headless.
    "snake.exe"
    "guess_price.exe"
    # GUI pump demos: persistent message loops, exercised with full window
    # semantics by the wie-runtime::micro_gui_window integration tests instead
    # (a CLI run here would just hit the slice watchdog).
    "gui_blit.exe" "gui_control.exe" "gui_d3d9.exe" "gui_d3d9_tex.exe"
    "gui_d3d9_depth.exe" "gui_demo.exe"
    # Draw-throughput fixture: renders a window in a bare loop for N frames and
    # asserts nothing; timed by hand (`make -C micro-exes gui_d3d9_bench`).
    "gui_d3d9_bench.exe"
    "gui_dialog.exe" "gui_edit.exe" "gui_menu.exe" "gui_text.exe"
    # Never exits by design; wie-runtime::headless_frame_stop runs it.
    "gui_paint_spin.exe"
    "notepad_smoke.exe"
    # Need outbound network / a live HTTP peer; environment-dependent.
    "http_get.exe" "wininet_http.exe"
    # Spawn CHILD half of the CreateProcess pair — validated indirectly by
    # spawn_child.exe, which stages and supervises it inside a bottle.
    "child_proc.exe"
    # Mojo channel CHILD halves: staged into their parent's bottle and driven
    # by it (the inherited pipe handle arrives on the command line).
    "mojo_child.exe" "mojo_child_fs.exe"
    # Cross-process DuplicateHandle child half, driven by xproc_dup_fs.
    "xproc_dup_child_fs.exe"
    # Cross-process memory child half, driven by xproc_mem_fs.
    "xproc_mem_child_fs.exe"
    # `CREATE_SUSPENDED` child half: created suspended, set up through
    # `VirtualAllocEx`/`WriteProcessMemory`, then resumed (or killed) by
    # suspended_spawn_fs.
    "suspended_spawn_child_fs.exe"
    # Live-shared-section child half, driven by xproc_share_fs.
    "xproc_share_child_fs.exe"
    # Stops at line 147: `fild`/`fistp` of a 64-bit integer past 2^53. An x87
    # register is a double here, which has no room for it.
    "cpu_rare_x87.exe"
  )
  if [[ -n "${WIE_SKIP_LONG_LOOP:-}" ]]; then
    SKIP_EXES+=("long_loop.exe")
  fi

  EXTRA_ARGS=(
    "cli_args.exe:-n 3 -m hi"
    "mbwc_lasterror.exe:"
    # Exits with the code its worker passed to TerminateProcess(self, 7).
    "terminate_self.exe:--expect-code 7"
    # Its contended half sleeps and wakes a few thousand times.
    "sync_in_guest.exe:--max-api 20000"
  )

  extra_args_for() {
    local name="$1" entry
    for entry in "${EXTRA_ARGS[@]:-}"; do
      [[ -z "$entry" ]] && continue
      if [[ "${entry%%:*}" == "$name" ]]; then
        echo "${entry#*:}"
        return
      fi
    done
  }

  skipped() {
    local name="$1" entry
    for entry in "${SKIP_EXES[@]:-}"; do
      [[ "$entry" == "$name" ]] && return 0
    done
    return 1
  }

  run_one_all_exe() {
    local exe="$1"
    local name="${exe##*/}"
    local args iso_root
    case "$name" in
      spawn_child.exe|worker_spawn.exe)
        # CreateProcess pair: stage child + parent in one bottle (the child
        # embeds the compile-time path C:\child_proc.exe); parent waits and
        # checks exit 42. worker_spawn issues the spawn from a CreateThread
        # worker instead of the primary thread.
        #
        # The child must also come up on the target backend. Only ONE
        # Hypervisor.framework VM exists per process, so a guest child shares
        # its parent's; a child that instead fell back to the iced interpreter
        # is what makes a Chromium GPU process take seconds to boot, and the
        # guest-level assertions cannot see the difference. `child_spawn` logs
        # the backend it gave each child, so this is where that is gated.
        SPAWN_ROOT="$(mktemp -d)"
        mkdir -p "$SPAWN_ROOT/drive_c"
        cp "$OUT/child_proc.exe" "$SPAWN_ROOT/drive_c/child_proc.exe"
        spawn_log="$(mktemp)"
        echo "--- run ${exe##*/} --root $SPAWN_ROOT ---"
        # `|| spawn_rc=$?` because the sweep runs under `set -e`.
        spawn_rc=0
        RUST_LOG="${RUST_LOG:+$RUST_LOG,}wiegui=info" \
          "$CLI" run "$exe" --root "$SPAWN_ROOT" </dev/null >"$spawn_log" 2>&1 \
          || spawn_rc=$?
        cat "$spawn_log"
        rm -rf "$SPAWN_ROOT"
        if [[ "$spawn_rc" -ne 0 ]]; then
          rm -f "$spawn_log"
          return "$spawn_rc"
        fi
        want_backend="vm"
        [[ "${WIE_CPU:-vm}" == "iced" ]] && want_backend="iced"
        # `tracing_subscriber` colours its field names even into a pipe, so
        # strip the SGR escapes before matching.
        plain="$(sed -e $'s/\x1b\\[[0-9;]*m//g' "$spawn_log")"
        child_line="$(grep 'child guest process started' <<<"$plain" || true)"
        if [[ -z "$child_line" ]]; then
          echo "FAIL: no 'child guest process started' log line — the child spawn" \
            "never happened (or RUST_LOG lost the wiegui=info directive)" >&2
          rm -f "$spawn_log"
          return 1
        fi
        if ! grep -q "backend=$want_backend" <<<"$child_line"; then
          echo "FAIL: the guest child did not run on the $want_backend backend:" >&2
          echo "  $child_line" >&2
          if [[ "$want_backend" == "vm" ]]; then
            echo "  (one VM per process — WIE_CPU=vm but the child could not" \
              "join the parent's session; check the hypervisor entitlement and" \
              "the shared-VM span allocator)" >&2
          fi
          rm -f "$spawn_log"
          return 1
        fi
        rm -f "$spawn_log"
        ;;
      modules.exe)
        # Requires guest identity C:\App\modules.exe: stage into a temp
        # bottle and run the IN-BOTTLE copy so host_path_to_guest remaps the
        # module path through drive_c (plain `run` keeps C:\modules.exe →
        # guest exit 3).
        MODULES_ROOT="$(mktemp -d)"
        mkdir -p "$MODULES_ROOT/drive_c/App"
        cp "$OUT/modules.exe" "$MODULES_ROOT/drive_c/App/"
        run_bottle_n2 "$MODULES_ROOT/drive_c/App/modules.exe" "$MODULES_ROOT" </dev/null
        rm -rf "$MODULES_ROOT"
        ;;
      mojo_pipe.exe|mojo_pipe_fs.exe)
        # Named-pipe Mojo handshake: the child half must sit in the same bottle
        # at drive_c's root, because the spawn path is a compile-time
        # `C:\mojo_child.exe` (or `mojo_child_fs.exe` for the CRT-free twin).
        MOJO_ROOT="$(mktemp -d)"
        mkdir -p "$MOJO_ROOT/drive_c"
        mojo_child="mojo_child.exe"
        [[ "${exe##*/}" == "mojo_pipe_fs.exe" ]] && mojo_child="mojo_child_fs.exe"
        cp "$OUT/$mojo_child" "$MOJO_ROOT/drive_c/$mojo_child"
        run_bottle_n2 "$exe" "$MOJO_ROOT" </dev/null
        local mojo_rc=$?
        rm -rf "$MOJO_ROOT"
        return "$mojo_rc"
        ;;
      xproc_dup_fs.exe)
        # Cross-process DuplicateHandle: the child half must sit in the same
        # bottle at drive_c's root, because the spawn path is a compile-time
        # `C:\\xproc_dup_child_fs.exe`. The parent duplicates an event and an
        # anonymous section into the child's table and the child pulls one back
        # out of the parent's.
        XPROC_ROOT="$(mktemp -d)"
        mkdir -p "$XPROC_ROOT/drive_c"
        cp "$OUT/xproc_dup_child_fs.exe" "$XPROC_ROOT/drive_c/xproc_dup_child_fs.exe"
        run_bottle_n2 "$exe" "$XPROC_ROOT" </dev/null
        local xproc_rc=$?
        rm -rf "$XPROC_ROOT"
        return "$xproc_rc"
        ;;
      xproc_mem_fs.exe)
        # Cross-process memory: the child half must sit in the same bottle at
        # drive_c's root, because the spawn path is a compile-time
        # `C:\\xproc_mem_child_fs.exe`. The parent allocates a page in the child
        # and writes into it; the child proves the bytes are in ITS address
        # space and writes the answer the parent reads back.
        MEM_ROOT="$(mktemp -d)"
        mkdir -p "$MEM_ROOT/drive_c"
        cp "$OUT/xproc_mem_child_fs.exe" "$MEM_ROOT/drive_c/xproc_mem_child_fs.exe"
        run_bottle_n2 "$exe" "$MEM_ROOT" </dev/null
        local mem_rc=$?
        rm -rf "$MEM_ROOT"
        return "$mem_rc"
        ;;
      vcpu_yield.exe)
        # Two children of 45 threads each outnumber the VM's 64 vCPUs; the
        # parent re-spawns its own image from `C:\vcpu_yield.exe`. A thread
        # that fell back to the interpreter still exits 0, so the log is gated.
        YIELD_ROOT="$(mktemp -d)"
        mkdir -p "$YIELD_ROOT/drive_c"
        cp "$OUT/vcpu_yield.exe" "$YIELD_ROOT/drive_c/vcpu_yield.exe"
        yield_log="$(mktemp)"
        yield_rc=0
        "$CLI" run "$exe" --root "$YIELD_ROOT" </dev/null >"$yield_log" 2>&1 || yield_rc=$?
        cat "$yield_log"
        rm -rf "$YIELD_ROOT"
        if [[ "$yield_rc" -eq 0 ]] && grep -q 'running it interpreted' "$yield_log"; then
          echo "FAIL: a guest thread ran interpreted — parked threads did not lend their vCPUs" >&2
          yield_rc=1
        fi
        rm -f "$yield_log"
        return "$yield_rc"
        ;;
      vcpu_primary_lend.exe|inherit_file.exe)
        # The parent re-spawns its own image, so it has to run in the bottle:
        # as a vCPU hog (its workers only all run once the primary lends), or
        # to read a file through an inherited handle.
        SELF_ROOT="$(mktemp -d)"
        mkdir -p "$SELF_ROOT/drive_c"
        cp "$exe" "$SELF_ROOT/drive_c/$name"
        self_rc=0
        "$CLI" run "$SELF_ROOT/drive_c/$name" --root "$SELF_ROOT" </dev/null || self_rc=$?
        rm -rf "$SELF_ROOT"
        return "$self_rc"
        ;;
      ctrl_c.exe)
        # SIGINT to the host, as Ctrl+C in the terminal sends it.
        ctrl_log="$(mktemp)"
        # A background job of a script ignores SIGINT; `set -m` undoes that.
        set -m
        "$CLI" run "$exe" </dev/null >"$ctrl_log" 2>&1 &
        ctrl_pid=$!
        set +m
        for _ in $(seq 1 200); do
          grep -q '^ready' "$ctrl_log" && break
          sleep 0.1
        done
        kill -INT "$ctrl_pid" 2>/dev/null
        ctrl_rc=0
        wait "$ctrl_pid" || ctrl_rc=$?
        cat "$ctrl_log"
        rm -f "$ctrl_log"
        return "$ctrl_rc"
        ;;
      exit_flush.exe)
        # The parent re-spawns its own image from `C:\exit_flush.exe`.
        FLUSH_ROOT="$(mktemp -d)"
        mkdir -p "$FLUSH_ROOT/drive_c"
        cp "$OUT/exit_flush.exe" "$FLUSH_ROOT/drive_c/exit_flush.exe"
        flush_rc=0
        "$CLI" run "$exe" --root "$FLUSH_ROOT" </dev/null || flush_rc=$?
        if [[ "$flush_rc" -eq 0 ]]; then
          # SIGTERM to the host: a parent and an in-process child each hold a
          # view write and a buffered handle write; both must reach the disk.
          "$CLI" run "$exe" --root "$FLUSH_ROOT" -- hang </dev/null &
          hang_pid=$!
          for _ in $(seq 1 600); do
            [[ -e "$FLUSH_ROOT/drive_c/exit_flush.ready" ]] && break
            sleep 0.1
          done
          kill -TERM "$hang_pid" 2>/dev/null
          hang_rc=0
          wait "$hang_pid" || hang_rc=$?
          for f in exit_flush_parent.bin exit_flush_child.bin; do
            got="$(head -c 1 "$FLUSH_ROOT/drive_c/$f" 2>/dev/null)$(dd if="$FLUSH_ROOT/drive_c/$f" bs=1 skip=4096 count=1 2>/dev/null)"
            if [[ "$got" != "VW" ]]; then
              echo "FAIL: $f lost writes across SIGTERM (got '$got')" >&2
              flush_rc=1
            fi
          done
          if [[ "$flush_rc" -eq 0 && "$hang_rc" -ne 143 ]]; then
            echo "FAIL: SIGTERM'd host exited $hang_rc, expected 143" >&2
            flush_rc=1
          fi
          [[ "$flush_rc" -eq 0 ]] && echo "exit_flush: SIGTERM flush ok"
        fi
        rm -rf "$FLUSH_ROOT"
        return "$flush_rc"
        ;;
      suspended_spawn_fs.exe)
        # `CREATE_SUSPENDED`: the child half sits at drive_c's root because the
        # spawn path is a compile-time `C:\suspended_spawn_child_fs.exe`. It
        # writes `C:\spawn_sentinel.txt` as its first action, which is how the
        # parent proves a killed suspended child never ran.
        SPAWN_ROOT="$(mktemp -d)"
        mkdir -p "$SPAWN_ROOT/drive_c"
        cp "$OUT/suspended_spawn_child_fs.exe" "$SPAWN_ROOT/drive_c/suspended_spawn_child_fs.exe"
        run_bottle_n2 "$exe" "$SPAWN_ROOT" </dev/null
        local spawn_rc=$?
        rm -rf "$SPAWN_ROOT"
        return "$spawn_rc"
        ;;
      xproc_share_fs.exe)
        # Live shared memory: both sides hold their view of one anonymous
        # section open, so each has to see the other's writes without either
        # unmapping. The child half is staged at drive_c's root for the same
        # compile-time spawn path as xproc_dup.
        SHARE_ROOT="$(mktemp -d)"
        mkdir -p "$SHARE_ROOT/drive_c"
        cp "$OUT/xproc_share_child_fs.exe" "$SHARE_ROOT/drive_c/xproc_share_child_fs.exe"
        run_bottle_n2 "$exe" "$SHARE_ROOT" </dev/null
        local share_rc=$?
        rm -rf "$SHARE_ROOT"
        return "$share_rc"
        ;;
      msvcrt_gaps.exe)
        # fgetwc/getc consume injected console stdin ("AB"); without it the
        # first fgetwc hits EOF → guest exit 1. The full behavioural gate
        # lives in crates/wie-runtime/tests/micro_msvcrt_gaps.rs.
        STDIN_FIX="$(mktemp)"
        iso_root="$(mktemp -d)"
        printf 'AB' >"$STDIN_FIX"
        run_one "$exe" --root "$iso_root" --stdin "$STDIN_FIX" </dev/null
        rm -rf "$STDIN_FIX" "$iso_root"
        ;;
      read_file.exe)
        # Reads C:\App\n2_in.txt ("hello-n2", OPEN_EXISTING): stage the
        # fixture into a temp bottle (original N2 contract).
        N2IN_ROOT="$(mktemp -d)"
        mkdir -p "$N2IN_ROOT/drive_c/App"
        printf 'hello-n2' >"$N2IN_ROOT/drive_c/App/n2_in.txt"
        run_bottle_n2 "$exe" "$N2IN_ROOT" </dev/null
        rm -rf "$N2IN_ROOT"
        ;;
      vfs_roundtrip.exe)
        # D:↔C: UTF-8 round-trip: needs a bottle (copy target) plus a
        # --drive-d bridge with the staged fixture; verify both outputs on
        # the host side (byte-identical copy; stamped, Unicode output).
        VFS_BOTTLE="$(mktemp -d)"
        VFS_DRIVE_D="$(mktemp -d)"
        mkdir -p "$VFS_BOTTLE/drive_c/App"
        FIXTURE="$ROOT/micro-exes/vfs_roundtrip/fixture_utf8.txt"
        cp "$FIXTURE" "$VFS_DRIVE_D/vfs_in.txt"
        run_bottle_n2 "$exe" "$VFS_BOTTLE" --drive-d "$VFS_DRIVE_D" </dev/null
        if [[ ! -f "$VFS_BOTTLE/drive_c/App/vfs_copy.txt" ]]; then
          echo "FAIL: vfs_copy.txt not created in bottle" >&2
          rm -rf "$VFS_BOTTLE" "$VFS_DRIVE_D"
          return 1
        fi
        if ! cmp -s "$FIXTURE" "$VFS_BOTTLE/drive_c/App/vfs_copy.txt"; then
          echo "FAIL: bottle copy is not byte-identical to fixture" >&2
          rm -rf "$VFS_BOTTLE" "$VFS_DRIVE_D"
          return 1
        fi
        if [[ ! -f "$VFS_DRIVE_D/vfs_out.txt" ]]; then
          echo "FAIL: vfs_out.txt not written back to host D:" >&2
          rm -rf "$VFS_BOTTLE" "$VFS_DRIVE_D"
          return 1
        fi
        if ! grep -q -e '---WIE_VFS---' "$VFS_DRIVE_D/vfs_out.txt"; then
          echo "FAIL: vfs_out.txt missing stamp" >&2
          rm -rf "$VFS_BOTTLE" "$VFS_DRIVE_D"
          return 1
        fi
        if ! grep -q 'Привет' "$VFS_DRIVE_D/vfs_out.txt"; then
          echo "FAIL: Russian missing in host output" >&2
          rm -rf "$VFS_BOTTLE" "$VFS_DRIVE_D"
          return 1
        fi
        if ! grep -q '你好' "$VFS_DRIVE_D/vfs_out.txt"; then
          echo "FAIL: Chinese missing in host output" >&2
          rm -rf "$VFS_BOTTLE" "$VFS_DRIVE_D"
          return 1
        fi
        rm -rf "$VFS_BOTTLE" "$VFS_DRIVE_D"
        ;;
      write_file.exe)
        # Writes C:\App\n2_out.txt through the VFS; verify the host-side
        # file actually landed with the expected content (guest exit 0 alone
        # would not prove the write left the emulator).
        N2OUT_ROOT="$(mktemp -d)"
        mkdir -p "$N2OUT_ROOT/drive_c/App"
        run_bottle_n2 "$exe" "$N2OUT_ROOT" </dev/null
        if [[ ! -f "$N2OUT_ROOT/drive_c/App/n2_out.txt" ]]; then
          echo "FAIL: n2_out.txt not created on host" >&2
          rm -rf "$N2OUT_ROOT"
          return 1
        fi
        if ! grep -q 'WIE_N2' "$N2OUT_ROOT/drive_c/App/n2_out.txt"; then
          echo "FAIL: n2_out.txt content mismatch" >&2
          rm -rf "$N2OUT_ROOT"
          return 1
        fi
        rm -rf "$N2OUT_ROOT"
        ;;
      dll_lifecycle*.exe)
        # Twenty load/unload cycles with the CRT cost more stops than the cap.
        iso_root="$(mktemp -d)"
        run_one "$exe" --root "$iso_root" --app-dir "$OUT" --max-api 100000 </dev/null
        rm -rf "$iso_root"
        ;;
      dll_*.exe)
        # DLL tests load their sibling *_funcs.dll files by bare name, so the
        # whole out/ folder is named explicitly with --app-dir (the default
        # `wie run` staging copies only the exe itself).
        iso_root="$(mktemp -d)"
        run_one "$exe" --root "$iso_root" --app-dir "$OUT" </dev/null
        rm -rf "$iso_root"
        ;;
      *)
        iso_root="$(mktemp -d)"
        args="$(extra_args_for "$name")"
        if [[ -n "$args" ]]; then
          run_one "$exe" --root "$iso_root" $args </dev/null
        else
          run_one "$exe" --root "$iso_root" </dev/null
        fi
        rm -rf "$iso_root"
        ;;
    esac
  }

  run_all_exes() {
    local exe name
    local -a queue=()
    shopt -s nullglob
    for exe in "$OUT"/*.exe; do
      name="${exe##*/}"
      if skipped "$name"; then
        echo "--- skip $name (see SKIP_EXES) ---"
        continue
      fi
      queue+=("$exe")
    done
    shopt -u nullglob

    if [[ "$JOBS" -le 1 ]]; then
      for exe in "${queue[@]}"; do
        run_one_all_exe "$exe"
      done
      return
    fi

    # Parallel sweep: each exe runs in its own isolated temp bottle; FIFO wait
    # stays compatible with macOS bash 3.2 (no `wait -n`).
    local log_dir
    log_dir="$(mktemp -d)"
    local -a pids=() names=() logs=() failed=()
    local i pid nm lf rc
    echo "--- running ${#queue[@]} exes with -j ${JOBS} ---"
    for exe in "${queue[@]}"; do
      name="${exe##*/}"
      lf="$log_dir/$name.log"
      ( run_one_all_exe "$exe" ) >"$lf" 2>&1 &
      pids+=("$!")
      names+=("$name")
      logs+=("$lf")
      if [[ "${#pids[@]}" -ge "$JOBS" ]]; then
        pid="${pids[0]}"
        nm="${names[0]}"
        lf="${logs[0]}"
        pids=("${pids[@]:1}")
        names=("${names[@]:1}")
        logs=("${logs[@]:1}")
        rc=0
        wait "$pid" || rc=$?
        if [[ "$rc" -ne 0 ]]; then
          echo "FAIL: $nm (exit $rc)" >&2
          cat "$lf" >&2
          failed+=("$nm")
        fi
      fi
    done
    for i in "${!pids[@]}"; do
      rc=0
      wait "${pids[$i]}" || rc=$?
      if [[ "$rc" -ne 0 ]]; then
        echo "FAIL: ${names[$i]} (exit $rc)" >&2
        cat "${logs[$i]}" >&2
        failed+=("${names[$i]}")
      fi
    done
    rm -rf "$log_dir"
    if [[ "${#failed[@]}" -gt 0 ]]; then
      echo "=== micro-suite (all): ${#failed[@]} failed: ${failed[*]} ===" >&2
      return 1
    fi
  }

  if [[ "$CATEGORY" == "all" ]]; then
    run_all_exes
  fi

  # Single-exe selector: the same run_one() choke point the categories use.
  # An explicitly named exe is never filtered by SKIP_EXES (asking for one is
  # the point) but a note is printed so a known-unrunnable guest is not a
  # surprise.
  if [[ "$CATEGORY" == "exe" ]]; then
    if skipped "${ONLY_EXE}.exe"; then
      echo "--- note: ${ONLY_EXE}.exe is in SKIP_EXES; running it anyway on explicit request ---"
    fi
    local target="$OUT/${ONLY_EXE}.exe"
    if [[ ! -f "$target" ]]; then
      echo "run-micro-suite: no such guest: $target" >&2
      exit 1
    fi
    # Args: explicit trailing words win, else the sweep's EXTRA_ARGS entry for
    # this exe (so `exe cli_args` behaves like the `all` sweep's cli_args run).
    local -a args=()
    if [[ "${#EXE_ARGS[@]}" -gt 0 ]]; then
      args=("${EXE_ARGS[@]}")
    else
      local from_table
      from_table="$(extra_args_for "${ONLY_EXE}.exe")"
      [[ -n "$from_table" ]] && read -r -a args <<<"$from_table"
    fi
    # The CreateProcess pair needs the same bottle the `all` sweep builds: the
    # child at drive_c's root, because the spawn path is a compile-time
    # `C:\child_proc.exe`. Without it the guest fails with ERROR_FILE_NOT_FOUND
    # and the identity assertions never run.
    # The Mojo handshake pair: the child half must sit at drive_c's root, the
    # same staging the `all` sweep gives it.
    if [[ "${ONLY_EXE}" == "mojo_pipe" || "${ONLY_EXE}" == "mojo_pipe_fs" ]]; then
      local mojo_root mojo_child
      mojo_child="mojo_child.exe"
      [[ "${ONLY_EXE}" == "mojo_pipe_fs" ]] && mojo_child="mojo_child_fs.exe"
      make -C "$ROOT/micro-exes" "out/${mojo_child%.exe}.exe" >/dev/null
      mojo_root="$(mktemp -d)"
      mkdir -p "$mojo_root/drive_c"
      cp "$OUT/$mojo_child" "$mojo_root/drive_c/$mojo_child"
      run_one "$target" --root "$mojo_root" "${args[@]+"${args[@]}"}"
      local mojo_rc=$?
      rm -rf "$mojo_root"
      return "$mojo_rc"
    fi

    if [[ "${ONLY_EXE}" == "xproc_dup_fs" ]]; then
      local xproc_root
      make -C "$ROOT/micro-exes" xproc_dup >/dev/null
      xproc_root="$(mktemp -d)"
      mkdir -p "$xproc_root/drive_c"
      cp "$OUT/xproc_dup_child_fs.exe" "$xproc_root/drive_c/xproc_dup_child_fs.exe"
      run_one "$target" --root "$xproc_root" "${args[@]+"${args[@]}"}"
      local xproc_rc=$?
      rm -rf "$xproc_root"
      return "$xproc_rc"
    fi

    if [[ "${ONLY_EXE}" == "xproc_mem_fs" ]]; then
      local mem_root
      make -C "$ROOT/micro-exes" xproc_mem >/dev/null
      mem_root="$(mktemp -d)"
      mkdir -p "$mem_root/drive_c"
      cp "$OUT/xproc_mem_child_fs.exe" "$mem_root/drive_c/xproc_mem_child_fs.exe"
      run_one "$target" --root "$mem_root" "${args[@]+"${args[@]}"}"
      local mem_rc=$?
      rm -rf "$mem_root"
      return "$mem_rc"
    fi

    if [[ "${ONLY_EXE}" == "suspended_spawn_fs" ]]; then
      local spawn_root
      make -C "$ROOT/micro-exes" suspended_spawn >/dev/null
      spawn_root="$(mktemp -d)"
      mkdir -p "$spawn_root/drive_c"
      cp "$OUT/suspended_spawn_child_fs.exe" "$spawn_root/drive_c/suspended_spawn_child_fs.exe"
      run_one "$target" --root "$spawn_root" "${args[@]+"${args[@]}"}"
      local spawn_rc=$?
      rm -rf "$spawn_root"
      return "$spawn_rc"
    fi

    if [[ "${ONLY_EXE}" == "xproc_share_fs" ]]; then
      local share_root
      make -C "$ROOT/micro-exes" xproc_share >/dev/null
      share_root="$(mktemp -d)"
      mkdir -p "$share_root/drive_c"
      cp "$OUT/xproc_share_child_fs.exe" "$share_root/drive_c/xproc_share_child_fs.exe"
      run_one "$target" --root "$share_root" "${args[@]+"${args[@]}"}"
      local share_rc=$?
      rm -rf "$share_root"
      return "$share_rc"
    fi

    if [[ "${ONLY_EXE}" == "vcpu_yield" || "${ONLY_EXE}" == "vcpu_primary_lend" || "${ONLY_EXE}" == "exit_flush" ]]; then
      run_one_all_exe "$target"
      return $?
    fi

    if [[ "${ONLY_EXE}" == "spawn_child" || "${ONLY_EXE}" == "worker_spawn" ]]; then
      make -C "$ROOT/micro-exes" child_proc >/dev/null
      local spawn_root
      spawn_root="$(mktemp -d)"
      mkdir -p "$spawn_root/drive_c"
      cp "$OUT/child_proc.exe" "$spawn_root/drive_c/child_proc.exe"
      run_one "$target" --root "$spawn_root" "${args[@]+"${args[@]}"}"
      local spawn_rc=$?
      rm -rf "$spawn_root"
      return "$spawn_rc"
    fi

    # Same --app-dir staging the `all` sweep gives dll_* (they load their
    # sibling *_funcs.dll by bare name).
    if [[ "${ONLY_EXE}" == dll_* ]]; then
      run_one "$target" --app-dir "$OUT" ${args[@]+"${args[@]}"}
    elif [[ "${#args[@]}" -gt 0 ]]; then
      run_one "$target" "${args[@]}"
    else
      run_one "$target"
    fi
  fi

  if [[ "$CATEGORY" == "console_tests" ]]; then
    run_one "$OUT/console_cells.exe"
  fi

  if [[ "$CATEGORY" == "pthread_tests" ]]; then
    run_one "$OUT/pt_basic.exe"
    run_one "$OUT/pt_cond.exe"
    run_one "$OUT/iocp_park.exe"
  fi

  if [[ "$CATEGORY" == "cpp_exes" ]]; then
    run_one "$OUT/cpp_throw.exe"
    run_one "$OUT/cpp_dtor.exe"
    run_one "$OUT/cpp_multi_catch.exe"
    run_one "$OUT/cpp_types.exe"
    run_one "$OUT/cpp_threads.exe"
  fi

  if [[ "$CATEGORY" == "seh_exes" ]]; then
    run_one "$OUT/seh_access_violation.exe"
    run_one "$OUT/seh_div_zero.exe"
  fi

  if [[ "$CATEGORY" == "dll_tests" ]]; then
    # Same --app-dir staging as the `all` sweep.
    shopt -s nullglob
    for exe in "$OUT"/dll_*.exe; do
      [ -f "$exe" ] && run_one "$exe" --app-dir "$OUT" --max-api 100000
    done
    shopt -u nullglob
  fi

  echo "=== micro-suite (${CATEGORY}): ok ==="
}

if [[ "$MATRIX" == 1 ]]; then
  WIE_SKIP_LONG_LOOP=1 WIE_SUITE_CPU=iced run_suite
  echo "=== backend matrix: all backends passed ==="
else
  run_suite
fi
