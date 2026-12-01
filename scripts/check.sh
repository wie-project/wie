#!/usr/bin/env bash
# Pre-PR checklist and the single source of truth for what the gate runs:
# the four policy checks (file sizes, crate layering, the wie-winapi port
# boundary, the whole-state binding budget), fmt, clippy, the tests and the
# end-to-end micro-suite. Exits non-zero on first failure.
#
# Callers:
#   README.md / CONTRIBUTING.md      ./scripts/check.sh
#   .githooks/pre-commit             one cheap policy step (--only)
#   bacon.toml                       job "full-check" (all) and "s" (--only)
#   .github/workflows/ci.yml         the same steps, split across named CI steps
#   .github/workflows/release.yml    build-release-pgo.sh (unrelated)
#
# Usage:
#   scripts/check.sh                    every step, in the canonical order
#   scripts/check.sh --only <step>      just that step (repeatable)
#   scripts/check.sh --list             print the step names and exit
#
# `--only` exists for the callers that want one cheap policy check without the
# build/test cost behind it (the pre-commit hook, bacon's per-keystroke job, the
# two separately-named ci.yml steps). The policy checks are *functions below*,
# not separate scripts, so there is exactly one copy of each rule; a `--only`
# call runs the very same function the full gate runs.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

# The canonical order. A space-separated string, not an array: bash 3.2 (the
# macOS system bash) errors on expanding an empty array under `set -u`, and the
# other two scripts this one absorbed had that hazard documented.
ALL_STEPS="file-sizes dep-direction winapi-port state-bindings fmt clippy micro-exes nextest micro-suite entitlement perf"

usage() {
  cat <<EOF
usage: scripts/check.sh [--only <step>]... [--list]

Runs the pre-PR gate. Steps, in order:
$(printf '    %s\n' $ALL_STEPS)
EOF
}

# ---------------------------------------------------------------------------
# Step 1 — file-size policy (ADR-002)
#
#   - hard cap: 2000 lines per source file
#   - target:   <= 1000 lines per source file
# Exemptions: test files (tests.rs and anything under a tests/ directory) and
# pure data tables (see DATA_TABLES below; currently none). Exits non-zero when
# a non-exempt file exceeds the hard cap.
#
# First in the gate: it is ~1s, needs no toolchain, and fails on the change that
# is cheapest to fix (a file that grew).
# ---------------------------------------------------------------------------
check_file_sizes() {
  local HARD_CAP=2000

  # Pure data tables that legitimately exceed the cap (ADR-002 exception).
  # Keep this list minimal and commented; prefer splitting over extending it.
  # Intentionally empty: the only entry this list ever had pointed at
  # `dispatch_table/names.rs`, which is now `dispatch_table/names/mod.rs` and is
  # under the hard cap anyway. Add a row here only for a file that really is over
  # HARD_CAP and really is pure data.
  local DATA_TABLES=()

  local fail=0 f rel t lines
  while IFS= read -r -d '' f; do
    rel="${f#"$ROOT"/}"
    case "$rel" in
      */tests.rs|*/tests/*) continue ;; # test files exempt
    esac
    # `set -u` + an empty array is an unbound-variable error on bash 3.2 (the
    # macOS system bash), so skip the loop when the list is empty.
    if (( ${#DATA_TABLES[@]} > 0 )); then
      for t in "${DATA_TABLES[@]}"; do
        if [[ "$rel" == "$t" ]]; then
          continue 2
        fi
      done
    fi
    lines=$(wc -l < "$f" | tr -d ' ')
    if (( lines > HARD_CAP )); then
      echo "OVER CAP ($lines > $HARD_CAP): $rel"
      fail=1
    fi
  done < <(find "$ROOT/crates" -name '*.rs' -not -path '*/target/*' -print0)

  if (( fail )); then
    echo "file-size policy violated (cap $HARD_CAP lines, see check_file_sizes() in scripts/check.sh)"
    exit 1
  fi
  echo "file sizes ok (hard cap $HARD_CAP)"
}

# ---------------------------------------------------------------------------
# Step 2 — workspace crate dependency direction (CLAUDE.md "Architecture":
#   wie-pe -> wie-cpu -> wie-winapi -> wie-runtime -> wie-cli)
#
# Nothing in the test suite asserts this: when this check was added there were 0
# architecture-boundary tests, so a new `use` or a new `path` entry could invert
# the layering and all 1,884 tests would still pass. This makes the layering
# explicit and machine-checked.
#
# A deliberate architecture change is a ONE-LINE edit: update EXPECTED_EDGES
# below. Entries are "from -> to" for NORMAL dependencies. Workspace-internal
# dev-dependencies are held to a separate (currently empty) list because a lower
# layer's tests reaching upward is a different, equally real violation.
#
# Out of scope: external crates — `criterion` (dev-dep of wie-cpu) and the
# platform-gated macOS deps in wie-cli (muda, rfd, objc2*, wgpu, pollster,
# bytemuck). This check is about *internal* workspace edges only, so a new third-
# party crate never needs an entry here.
#
# Accepted deviation, encoded deliberately below: `wie-cli` depends on
# `wie-winapi` directly and reaches around `wie-runtime`
# (crates/wie-cli/src/main.rs calls console::profile_sigint_armed() /
# ensure_hooks_installed()). That lets the CLI call a WinAPI handler without
# RuntimeSession's lock and in-guest-callback invariants. It is listed in
# EXPECTED_EDGES so a future reader sees it as known, not as drift. Revisit it by
# editing this list, not by silencing the check.
#
# Before the expensive build steps: it costs ~1s (cargo metadata, no compile)
# and is the only check that fails on an architecture change, so it should stop
# the gate before anything expensive starts. Exits non-zero if the observed
# internal edge set differs from the expected one.
# ---------------------------------------------------------------------------
check_deps() {
  # The `cd` is inside the function-subshell below (see extract_edges), not here:
  # a bare `cd` in a function would change the cwd of the whole gate.
  #
  # -------------------------------------------------------------------------
  # EXPECTED INTERNAL EDGE SET — the single source of truth.
  # One line here = one deliberate architecture change.
  # -------------------------------------------------------------------------
  # `wie-cli -> wie-winapi` was here until ADR-0006 decision 3 landed. It is
  # now a *forbidden* edge, not a missing one: the CLI is host code and reaches
  # WinAPI only through `wie_runtime::host` (the session's published surface),
  # so it cannot bypass `RuntimeSession`'s lock and in-guest-callback
  # invariants. Adding the dependency back shows up below as an UNEXPECTED
  # edge; that is the failure this line's absence buys.
  local EXPECTED_EDGES=(
    "wie-cli -> wie-pe"
    "wie-cli -> wie-runtime"
    "wie-runtime -> wie-cpu"
    "wie-runtime -> wie-pe"
    "wie-runtime -> wie-winapi"
    "wie-winapi -> wie-cpu"
    "wie-winapi -> wie-pe"
  )

  # Expected workspace-internal *dev*-dependency edges ("from -> to"). Empty by
  # design: every crate is a leaf in the layering, so a lower layer's tests must
  # not reach into a higher one (e.g. wie-cpu dev-depending on wie-runtime would
  # make wie-cpu's test build depend on the whole stack above it).
  local EXPECTED_DEV_EDGES=()

  # `cargo metadata` needs a toolchain; ci.yml, the pre-commit hook and the rest
  # of this script set one up before this runs. Run it twice and split the two
  # edge classes out of it; `--quiet` keeps cargo's "Updating crates.io index"
  # chatter off the failure output. The subshell form (`name() ( ... )`) keeps
  # the `cd` scoped: this used to be a whole script, where the `cd` was free.
  extract_edges() ( # $1 = "normal" | "dev"
    cd "$ROOT"
    local want="$1"
    cargo metadata --quiet --format-version 1 --no-deps | CRATE_EDGE_KIND="$want" python3 -c '
import json, os, sys
want = os.environ["CRATE_EDGE_KIND"]
md = json.load(sys.stdin)
rows = []
for p in md["packages"]:
    src = p["name"]
    for d in p["dependencies"]:
        if not d.get("path"):
            continue  # external crate: out of scope (criterion, wgpu, objc2*, ...)
        if (d.get("kind") or "normal") == want:
            rows.append(src + " -> " + d["name"])
print("\n".join(sorted(rows)))
'
  )

  # One row per line. Never `printf '%s\n' $rows` unquoted: that word-splits
  # "a -> b" into three tokens and prints the arrow on its own line.
  print_rows() {
    while IFS= read -r row; do
      [[ -n "$row" ]] && printf '  %s\n' "$row"
    done
  }

  local expected_sorted expected_dev_sorted observed_sorted observed_dev_sorted
  local extra missing extra_dev missing_dev n fail

  expected_sorted=$(printf '%s\n' "${EXPECTED_EDGES[@]}" | sed '/^$/d' | sort)
  expected_dev_sorted=$(printf '%s\n' "${EXPECTED_DEV_EDGES[@]:-}" | sed '/^$/d' | sort)
  observed_sorted=$(extract_edges normal | sed '/^$/d' | sort)
  observed_dev_sorted=$(extract_edges dev | sed '/^$/d' | sort)

  fail=0

  extra=$(comm -13 <(printf '%s\n' "$expected_sorted") <(printf '%s\n' "$observed_sorted"))
  if [[ -n "$extra" ]]; then
    echo "UNEXPECTED internal dependency edge(s) [normal] (new, not in EXPECTED_EDGES in check_deps() in scripts/check.sh):"
    printf '%s\n' "$extra" | print_rows
    fail=1
  fi

  missing=$(comm -23 <(printf '%s\n' "$expected_sorted") <(printf '%s\n' "$observed_sorted"))
  if [[ -n "$missing" ]]; then
    echo "MISSING internal dependency edge(s) [normal] (removed; the layer chain documented in CLAUDE.md no longer holds):"
    printf '%s\n' "$missing" | print_rows
    fail=1
  fi

  # Reported separately from normal deps so the message says which class moved.
  # An internal dev-dep that is not in EXPECTED_DEV_EDGES is drift.
  extra_dev=$(comm -13 <(printf '%s\n' "$expected_dev_sorted") <(printf '%s\n' "$observed_dev_sorted"))
  if [[ -n "$extra_dev" ]]; then
    echo "UNEXPECTED internal dependency edge(s) [dev] (a lower layer must not dev-depend on a higher one; no internal dev-deps are expected):"
    printf '%s\n' "$extra_dev" | print_rows
    fail=1
  fi

  missing_dev=$(comm -23 <(printf '%s\n' "$expected_dev_sorted") <(printf '%s\n' "$observed_dev_sorted"))
  if [[ -n "$missing_dev" ]]; then
    echo "MISSING internal dependency edge(s) [dev] (was listed in EXPECTED_DEV_EDGES and has been removed):"
    printf '%s\n' "$missing_dev" | print_rows
    fail=1
  fi

  if (( fail )); then
    echo "dependency-direction policy violated (see check_deps() in scripts/check.sh)"
    echo "to accept an architecture change, edit EXPECTED_EDGES at the top of check_deps()."
    exit 1
  fi

  n=$(printf '%s\n' "$observed_sorted" | sed '/^$/d' | wc -l | tr -d ' ')
  echo "crate dependency direction ok ($n internal normal edges, ${#EXPECTED_EDGES[@]} expected, 0 internal dev edges)"
}

# ---------------------------------------------------------------------------
# Step 2b — the `wie-winapi` port boundary (ADR-0006).
#
# `wie-winapi` publishes `wie_winapi::port`. `wie-runtime` is supposed to use it
# and nothing else. Before this check, both statements were documentation: the
# crate root re-exported ~60 names flat out of `state`, so "the runtime needs
# this type" and "the runtime reaches into the emulator's guts" looked
# identical, and a rename inside `state` was a breaking cross-crate change.
#
# Nothing in the test suite asserts this either — that is precisely why ADR-0006
# calls the gate the artefact and the port module "documentation, not
# enforcement". Two rules, both mechanical:
#
#   R1  no `wie_winapi::<module>::` path for a module the port re-exports from:
#       user32 gdi32 present winmm kernel32 dll_loader pthread seh
#   R2  no direct `WinApiState` field poke for a class the port has an accessor
#       for: .heap_state .file_io .module_state .dll_states .message_queue
#       .kernel.threads .display
#
# Comment lines are skipped: a doc comment naming a module cannot reach it.
#
# A deliberate exception is a ONE-LINE edit below. That is the intended cost —
# it makes a new deep reach a reviewable decision rather than an accident. If
# ALLOWED_DEEP ever approaches the size of the reference count (~400), the gate
# is not constraining anything and the port surface needs widening instead.
#
# There is no known wide surface left: the scheduler handle closed
# `state.kernel.sync` and `port::WinApiStateSeed` closed the struct literal, and
# R2/R3 gate both. `ALLOWED_DEEP` is empty and should stay that way.
#
# Costs ~10ms (grep, no build), so it runs next to dep-direction, before
# anything expensive.
# ---------------------------------------------------------------------------
check_winapi_port() {
  # -------------------------------------------------------------------------
  # THE ALLOW-LIST — the single source of truth for remaining deep reach.
  # One line here = one deliberate exception. Entries are "path:why".
  # -------------------------------------------------------------------------
  local ALLOWED_DEEP=()

  # Modules the port re-exports from; `wie_winapi::<mod>::` is no longer theirs.
  # `sync_obj` is here because `SyncState` is reached through
  # `WinApiState::scheduler()` — the module path is not a way in any more.
  local GATED_MODULES="user32|gdi32|present|winmm|kernel32|dll_loader|pthread|seh|sync_obj"

  # `WinApiState` field classes the port has accessors for. `kernel` covers both
  # `kernel.threads` and `kernel.sync`; the latter is the scheduler handle's
  # subject and the reason that handle exists at all.
  local GATED_FIELDS="heap_state|file_io|module_state|dll_states|message_queue|kernel"

  # State structs that have a port constructor. A literal names every field,
  # which is what kept these un-opaque — `WinApiState` has `for_session` and
  # `empty`, the rest are only ever built inside `wie-winapi`. `VolumeConfig`
  # and `DisplayMetrics` are deliberately absent: they are small value types the
  # runtime legitimately constructs.
  local GATED_STRUCTS="WinApiState|HeapState|ProcessState|FileIoState|KernelState|ModuleState|SyncState"

  # Both halves of the crate. An integration test that calls a WinAPI handler
  # by name is the documented deadlock class and is the pattern a reader copies
  # from, so it is gated exactly like `src` — leaving `tests/` out would hold
  # the line in the harder place and drop it in the more influential one.
  local srcs=(
    "$ROOT/crates/wie-runtime/src"
    "$ROOT/crates/wie-runtime/tests"
  )
  local fail=0 hits allowed extra

  # Drop comment-only lines, keeping grep's "file:line:content" shape so a
  # failure names the site. Then subtract the allow-list, which is why an
  # exception has to be spelled out rather than tolerated by a regex.
  strip_and_subtract() ( # stdin = raw grep hits, $1 = rule label
    local rule="$1" line keep
    while IFS= read -r line; do
      [[ -z "$line" ]] && continue
      # "file:line:   // ..." — indentation before the comment marker varies.
      if [[ "$line" =~ ^[^:]+:[0-9]+:[[:space:]]*// ]]; then
        continue
      fi
      keep=1
      # `set -u` + empty array is an unbound-variable error on bash 3.2.
      if (( ${#ALLOWED_DEEP[@]} > 0 )); then
        for allowed in "${ALLOWED_DEEP[@]}"; do
          case "$line" in
            *"${allowed%%:*}"*) keep=0 ; break ;;
          esac
        done
      fi
      if (( keep )); then
        printf '%s\n' "$line"
      fi
    done
    # The subshell's status is the command substitution's, and `set -e` would
    # read a "no surviving hits" exit code as a failure. Always succeed; the
    # caller decides pass/fail from empty vs non-empty output.
    return 0
  )

  # --- R1: module-qualified reach -------------------------------------------
  # Two shapes, because both existed in the code ADR-0006 measured:
  #
  #   R1a  a path        `wie_winapi::present::frame_timing_enabled()`
  #   R1b  a bare name inside an import group
  #        `use wie_winapi::{HandlerContext, gdi32, user32};`
  #
  # R1b is the one that matters most: importing the module and calling
  # `user32::handle_get_dc` by name is how a test reached a WinAPI handler
  # directly, and a path-only grep misses it. So R1b first joins each
  # `use [pub use] wie_winapi…;` statement (they wrap) into one line, then
  # looks for a gated module name in item position.
  hits=$(
    {
      grep -rnE "wie_winapi::($GATED_MODULES)(::|[,;}])" "${srcs[@]}" || true
      # The same thing written as an inline group: `wie_winapi::{…, user32}`
      # as an expression rather than a `use`. Legal Rust, and a path-only grep
      # reads the `{` where it expects the module name.
      grep -rnE "wie_winapi::\{[^}]*\b($GATED_MODULES)\b[^}]*\}" "${srcs[@]}" || true
      find "${srcs[@]}" -name '*.rs' -print0 \
        | xargs -0 awk '
            function flush() {
              if (buf != "") printf "%s:%d:%s\n", file, start, buf
              buf = ""
            }
            FNR == 1 { flush() }
            {
              line = $0
              sub(/^[[:space:]]+/, "", line)
              if (line ~ /^\/\//) { flush(); next }
              if (buf != "") { buf = buf " " line; if (line ~ /;/) flush(); next }
              if (line ~ /^(pub )?use wie_winapi/) { buf = line; start = FNR; file = FILENAME }
              if (line ~ /;/) flush()
            }
            END { flush() }
          ' \
        | grep -E "[{,[:space:]]($GATED_MODULES)[[:space:],;}]" || true
    } | sort -u | strip_and_subtract R1
  )
  if [[ -n "$hits" ]]; then
    echo "wie-runtime reaches into a gated wie_winapi module (use wie_winapi::port::… instead):"
    printf '%s\n' "$hits" | sed 's/^/  /'
    echo "  gated modules: ${GATED_MODULES//|/ }"
    fail=1
  fi

  # --- R2: direct field pokes ----------------------------------------------
  hits=$(
    {
      grep -rnE "\.($GATED_FIELDS)\b|\.display[[:space:]]*=[^=]" \
        "${srcs[@]}" || true
    } | sort -u | strip_and_subtract R2
  )
  if [[ -n "$hits" ]]; then
    echo "wie-runtime pokes a WinApiState field directly (use the port accessor instead):"
    printf '%s\n' "$hits" | sed 's/^/  /'
    echo "  accessor table: docs/adr/0006-winapi-port-module.md / crates/wie-winapi/src/port.rs"
    fail=1
  fi

  # --- R3: state struct literals -------------------------------------------
  # A literal names every field, so one literal publishes the whole struct —
  # that is why `WinApiState` and the five structs inside it could not be
  # opaque. `WinApiState::for_session` / `::empty` are the way in. `struct`,
  # `impl`, `for` and `dyn` headers are declarations, not literals.
  hits=$(
    {
      grep -rnE "\b($GATED_STRUCTS)[[:space:]]*\{" "${srcs[@]}" \
        | grep -vE "(struct|impl|for|dyn)[[:space:]]+($GATED_STRUCTS)" \
        | grep -vE -- "->[[:space:]]*([A-Za-z_0-9]+::)*($GATED_STRUCTS)" || true
    } | sort -u | strip_and_subtract R3
  )
  if [[ -n "$hits" ]]; then
    echo "wie-runtime builds a state struct by literal (use the port constructor):"
    printf '%s\n' "$hits" | sed 's/^/  /'
    echo "  constructors: WinApiState::for_session(SessionInit) / WinApiState::empty(heap_base, heap_end)"
    fail=1
  fi

  if (( fail )); then
    echo "winapi port boundary violated (see check_winapi_port() in scripts/check.sh)"
    echo "to accept a deep reach, add it to ALLOWED_DEEP at the top of check_winapi_port()."
    exit 1
  fi

  extra=""
  if (( ${#ALLOWED_DEEP[@]} > 0 )); then
    extra=", ${#ALLOWED_DEEP[@]} allow-listed"
  fi
  echo "winapi port boundary ok (0 gated module paths, 0 field pokes${extra})"
}

# ---------------------------------------------------------------------------
# Step 2c — whole-state binding budget (ADR-0005)
#
#   A handler that starts with `let state = &mut *ctx.state;` can reach all
#   eight sub-states and every DLL slot, which is exactly what ADR-0005's three
#   capability traits exist to stop — but a trait only constrains a handler that
#   takes one. Stage 2 narrowed every site the three traits can reach (ADR-0005's
#   implementation note has the per-cluster table); this budget is what keeps the
#   remaining inventory a *documented ceiling* rather than a number that grows.
#
#   It is a ceiling, not a target, and it is allowed to fall: a genuinely
#   multi-capability handler keeps the wide borrow (two mutable borrows of one
#   state are impossible), so raising it is a legitimate ONE-LINE edit of
#   MAX_WHOLE_STATE_BINDINGS. Lowering it is the point of every narrowing.
#
#   No test can assert this — the pattern is a source shape, not a runtime
#   property — so it is checked the same way check_winapi_port() checks its own.
# ---------------------------------------------------------------------------
check_state_bindings() {
  # 476 when ADR-0005's implementation note was written; 470 after stage 2
  # narrowed the six sites inside the three traits' reach; 439 after stage 3
  # added `LastErrorAccess` and narrowed the 31 handlers whose whole reach was
  # the last-error alias.
  #
  # What the remaining 439 still need, in descending order of how many bindings
  # each one blocks (ADR-0005 stage-3 note has the per-cluster table):
  #   - `window_state().windows` + the rest of the window machinery (focus,
  #     capture, menus, geometry, `touch_window_mirror`): excluded from
  #     `WindowDialogAccess` on purpose — that is `user32`'s, not a dialog's.
  #   - `heap_state.heap`: no capability; every allocating handler needs it.
  #   - `kernel.sync` / `kernel.threads`: no capability.
  #   - `file_io.{volumes,open_files,virtual_files,host_file_mounts}` and
  #     `process.{main_module_*,registry_keys}`: no capability.
  #   - each `DllId` slot (`d3d9`, `ws2`, `wininet`, `winmm`, `ole32`, …): a
  #     handler that owns a DLL slot has no capability to take.
  #   - `process.last_error` alongside one of the above (~100 sites): the
  #     capability now exists, but the handler needs a second reach too, and two
  #     mutable borrows of one state are impossible.
  local MAX_WHOLE_STATE_BINDINGS=439
  local hits count

  hits=$(grep -rn 'let state = &mut \*ctx\.state' "$ROOT/crates/wie-winapi/src" || true)
  count=0
  if [[ -n "$hits" ]]; then
    count=$(printf '%s\n' "$hits" | wc -l | tr -d ' ')
  fi

  if (( count > MAX_WHOLE_STATE_BINDINGS )); then
    echo "whole-state bindings: $count > budget $MAX_WHOLE_STATE_BINDINGS (ADR-0005)"
    printf '%s\n' "$hits" \
      | sed "s#^$ROOT/##" \
      | cut -d: -f1 \
      | sort | uniq -c | sort -rn \
      | sed 's/^/  /'
    echo "  a handler holding one of these reaches every sub-state and DLL slot,"
    echo "  so no capability trait constrains it. Narrow it instead:"
    echo "    - console-only      → cx = ctx.console() (ConsoleCall)"
    echo "    - dialog-only       → ctx.dialogs() / state_comm_dlg_none(ctx.dialogs())"
    echo "    - present-only      → a helper taking &mut dyn PresentAccess"
    echo "    - last-error only   → ctx.last_error() (LastErrorAccess)"
    echo "  If it genuinely needs two capabilities, raise the budget:"
    echo "    MAX_WHOLE_STATE_BINDINGS in check_state_bindings()."
    exit 1
  fi

  if (( count < MAX_WHOLE_STATE_BINDINGS )); then
    echo "whole-state bindings ok ($count < budget $MAX_WHOLE_STATE_BINDINGS, ADR-0005)"
    echo "  ramps down: set MAX_WHOLE_STATE_BINDINGS=$count so the gain cannot regress"
  else
    echo "whole-state bindings ok ($count = budget $MAX_WHOLE_STATE_BINDINGS, ADR-0005)"
  fi
}

# ---------------------------------------------------------------------------
# Step 7b — the release `wie` carries the hypervisor entitlement.
#
# `.cargo/config.toml` links `wie` through `scripts/cc-sign.sh`, which ad-hoc
# signs the output with `tools/hv-probe/hypervisor.plist`. Without that
# entitlement `hv_vm_create` returns HV_DENIED (0xfae94007) and the VM backend —
# the default on Apple silicon — cannot open at all.
#
# The signature is a property of the *link*, and it is invisible afterwards: a
# `strip` after linking, a `linker = "cc"` override, or any cargo setting that
# re-signs the artifact produces a binary that builds, passes every test, and
# cannot run the default backend on a user's Mac. CI builds that artifact for
# release, so the gate belongs there and here.
#
# No skip path, unlike `perf`: that one declines to measure a loaded host, which
# is a real reason. A missing binary has none — it runs after `micro-suite`,
# which builds the release binary.
# ---------------------------------------------------------------------------
check_entitlement() {
  local BIN="$ROOT/target/release/wie"
  local ENTITLEMENT="com.apple.security.hypervisor"

  if [[ ! -x "$BIN" ]]; then
    echo "entitlement: FAILED — no release binary at target/release/wie" >&2
    echo "  build it first: cargo build -p wie-cli --release" >&2
    return 1
  fi

  # `codesign -d --entitlements -` prints the plist on stdout and exits 0 even
  # for an unsigned binary ("code object is not signed at all" goes to stderr),
  # so the printed output is the only evidence. Check the text, not the status.
  if codesign -d --entitlements - "$BIN" 2>/dev/null | grep -q "$ENTITLEMENT"; then
    echo "entitlement: ok ($ENTITLEMENT, $(codesign -dv "$BIN" 2>&1 | awk -F= '/^Signature=/{print $2}'))"
  else
    echo "entitlement: FAILED — $BIN is not signed with $ENTITLEMENT" >&2
    echo "  the VM backend then fails with HV_DENIED (0xfae94007) even though" >&2
    echo "  every test passes. Check that .cargo/config.toml still links through" >&2
    echo "  scripts/cc-sign.sh and that nothing strips or re-signs the binary" >&2
    echo "  after the link (a [profile.release] strip, a linker override)." >&2
    return 1
  fi
}

# ---------------------------------------------------------------------------
# Step 8 — `perf` budget: long_loop wall-clock.
#
# CONTRIBUTING rule 2 makes the long_loop pin a pass/fail condition, so it needs
# a gate rather than a habit. Measured 2026-10-01 on a quiet host via the
# canonical suite path: 0.43/0.47/0.50 s (min/median/max, n=5), release JIT with
# the default `WIE_JIT_OPT=none`.
#
# Measured through `run-micro-suite.sh exe long_loop`, NOT by invoking
# `wie run` on the exe directly: that path also stages the exe into the bottle
# and reads ~0.7 s, which would fail this budget for a reason that has nothing
# to do with the JIT.
#
# Best-of-N, and the MEDIAN decides: interference only ever adds time, so a
# single slow run is host noise rather than a regression. `LONG_LOOP_MAX` is the
# budget's ceiling, deliberately the loose end of the documented 0.40-0.55 s
# range — a change that only trips the ceiling has genuinely slowed the guest.
#
# Not in CI: this is a timing gate, so it is meaningless on a shared runner where
# load varies run to run. Run it locally before opening a PR.
# ---------------------------------------------------------------------------
check_perf_budget() {
  local LONG_LOOP_MAX=0.55   # seconds
  local RUNS=5
  local SETTLE=30           # seconds; let a just-finished micro-suite decay
  # long_loop is single-threaded and burns one core by design, so any *other*
  # runnable work shows up directly in its wall time. Measured on this host:
  # ~0.26 s median at load ~0.5, ~0.5-0.7 s at load ~8. A budget check that
  # reports a number it knows is contaminated is worse than no check — it fails
  # PRs for reasons that have nothing to do with the code. Decline to measure.
  local MAX_LOAD="${WIE_PERF_MAX_LOAD:-2.0}"

  if [[ ! -x "$ROOT/target/release/wie" ]]; then
    echo "perf: SKIPPED — no release binary; run 'cargo build -p wie-cli --release' first"
    return 0
  fi

  local load
  load=$(sysctl -n vm.loadavg 2>/dev/null | tr -d '{}' | awk '{print $1}') || load=""
  if [[ -n "$load" ]] && awk "BEGIN {exit !($load > $MAX_LOAD)}"; then
    echo "perf: SKIPPED — host too loaded (1-min load ${load} > ${MAX_LOAD})."
    echo "  long_loop is single-threaded, so background work lands directly in its"
    echo "  wall time; measuring now would report the host, not the JIT. Close the"
    echo "  other work and re-run, or override with WIE_PERF_MAX_LOAD=<n>."
    return 0
  fi
  [[ -n "$load" ]] && echo "perf: host load ${load} (limit ${MAX_LOAD}) — proceeding"

  # A stale binary produces a plausible-looking number that measures nothing. That
  # is the worst failure mode for a timing gate, so check freshness loudly rather
  # than silently timing whatever happens to be in target/release.
  #
  # Test-only and bench files are excluded: they are `#[cfg(test)]`/`bench`-gated,
  # so they cannot change release codegen, and including them would make this
  # warning fire after almost any edit and train readers to ignore it. Match any
  # directory ending in `tests` (`tests/`, `paint_tests/`, …) plus `benches/`.
  local newer
  newer=$(find "$ROOT/crates" -name '*.rs' -newer "$ROOT/target/release/wie" \
            -not -path '*/tests/*' -not -path '*_tests/*' \
            -not -name '*_tests.rs' -not -name 'tests.rs' \
            -not -path '*/benches/*' -print -quit 2>/dev/null || true)
  if [[ -n "$newer" ]]; then
    echo "perf: WARNING — release binary is older than ${newer#$ROOT/}"
    echo "  timing a stale binary measures the wrong code; rebuild first:"
    echo "    cargo build -p wie-cli --release"
  fi

  # This step runs LAST, immediately after ~213 guest fixtures. Load average
  # decays over minutes, so a measurement taken now is contaminated no matter how
  # many samples it takes. Settle first.
  echo "perf: settling ${SETTLE}s before measuring (the micro-suite just loaded this host)"
  sleep "$SETTLE"

  # No `local -n` (nameref) here: that is bash 4.3+, and this script must also run
  # under macOS's /bin/bash 3.2. Results come back in the global PERF_SAMPLES.
  measure() {
    PERF_SAMPLES=()
    local i
    for ((i = 0; i < RUNS; i++)); do
      t=$( { /usr/bin/time -p "$ROOT/scripts/run-micro-suite.sh" exe long_loop; } 2>&1 \
          | awk '/^real/ {print $2; exit}' )
      if [[ -z "$t" ]]; then
        echo "perf: FAILED — could not time long_loop"
        echo "  check that micro-exes/out/long_loop.exe is built (make -C micro-exes)"
        echo "  and that target/release/wie exists (cargo build -p wie-cli --release)"
        return 1
      fi
      PERF_SAMPLES+=("$t")
    done
    return 0
  }

  # Median of the samples, after discarding gross cold-start outliers: the first
  # run can read an order of magnitude slow (page cache, CPU frequency ramp).
  PERF_SAMPLES=()
  measure || return 1
  local samples=("${PERF_SAMPLES[@]}")

  local sorted min kept=() median k
  sorted=$(printf '%s\n' "${samples[@]}" | sort -n)
  min=$(printf '%s\n' "$sorted" | head -1)
  while read -r k; do
    if awk "BEGIN {exit !($k < $min * 10)}"; then kept+=("$k"); fi
  done <<< "$sorted"
  median=$(printf '%s\n' "${kept[@]}" | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}')

  echo "perf: long_loop median ${median}s over ${#kept[@]} samples (budget ${LONG_LOOP_MAX}s)"
  echo "  samples: ${samples[*]}"

  if ! awk "BEGIN {exit !($median > $LONG_LOOP_MAX)}"; then
    echo "perf budget ok (long_loop median ${median}s)"
    return 0
  fi

  # Over budget: interference only ever adds time, and this host has just run the
  # whole suite. Settle again and re-measure before believing a regression.
  echo "perf: over budget — settling ${SETTLE}s and re-measuring before failing"
  sleep "$SETTLE"
  PERF_SAMPLES=()
  measure || return 1
  local retry=("${PERF_SAMPLES[@]}")
  local rmedian
  rmedian=$(printf '%s\n' "${retry[@]}" | sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}')
  echo "perf: re-measured median ${rmedian}s (samples: ${retry[*]})"

  if awk "BEGIN {exit !($rmedian > $LONG_LOOP_MAX)}"; then
    echo "perf budget violated: long_loop median ${rmedian}s > ${LONG_LOOP_MAX}s on two runs"
    echo "  host is still loaded if the load average is high — check before"
    echo "  treating this as a code regression; see docs/RUNBOOK.md."
    return 1
  fi
  echo "perf budget ok on re-measure (${rmedian}s) — the first reading was host noise"
}

# ---------------------------------------------------------------------------
# Steps 3-7. `micro-exes` MUST precede `nextest`: the integration tests under
# `crates/wie-runtime/tests/micro_gui_window/` exec the guest PEs that
# `micro-exes/out` produces. Built afterwards, they fail on a clean tree with
# "no such file", which reads like a code defect rather than a missing fixture.
# That ordering was a real bug fix; do not regress it.
# ---------------------------------------------------------------------------
step_header() {
  case "$1" in
    file-sizes)    echo "=== file sizes ===" ;;
    dep-direction) echo "=== crate dependency direction ===" ;;
    winapi-port)   echo "=== wie-winapi port boundary (ADR-0006) ===" ;;
    state-bindings) echo "=== whole-state binding budget (ADR-0005) ===" ;;
    fmt)           echo "=== cargo fmt ===" ;;
    clippy)        echo "=== cargo clippy (no -D warnings, but the deny-level entries in [workspace.lints.clippy] + each crate root DO fail this step) ===" ;;
    micro-exes)    echo "=== micro-exes (fixtures for the integration tests) ===" ;;
    nextest)       echo "=== cargo nextest ===" ;;
    micro-suite)   echo "=== micro-suite ===" ;;
    entitlement)   echo "=== codesign entitlement (the release wie can open the VM) ===" ;;
    perf)          echo "=== perf budget: long_loop ===" ;;
  esac
}

run_step() {
  case "$1" in
    file-sizes)    check_file_sizes ;;
    dep-direction) check_deps ;;
    winapi-port)   check_winapi_port ;;
    state-bindings) check_state_bindings ;;
    fmt)           cargo fmt --all --check --manifest-path "$ROOT/Cargo.toml" ;;
    clippy)
        cargo clippy --workspace --all-targets --manifest-path "$ROOT/Cargo.toml"
        # wie-cli's `gui` cargo feature (winit/wgpu presenter + the AppKit
        # panel bridges) is ON by default, so the workspace pass above already
        # lints the gated code. The headless build (`--no-default-features`)
        # is the other supported config — lint it too, or the `#[cfg]` halves
        # that only compile without the feature would silently rot.
        cargo clippy -p wie-cli --all-targets --no-default-features --manifest-path "$ROOT/Cargo.toml"
        ;;
    micro-exes)    make -C "$ROOT/micro-exes" ;;
    nextest)       cargo nextest run --workspace --manifest-path "$ROOT/Cargo.toml" ;;
    micro-suite)   "$ROOT/scripts/run-micro-suite.sh" ;;
    entitlement)   check_entitlement ;;
    perf)          check_perf_budget ;;
  esac
}

# --- argument parsing ------------------------------------------------------
# Empty until a --only is seen, so the first --only narrows rather than adds to
# an already-complete selection.
selected=""
ran_all=1

while (( $# )); do
  case "$1" in
    --list)
      printf '%s\n' $ALL_STEPS
      exit 0
      ;;
    --only)
      shift
      if (( $# == 0 )); then
        echo "check.sh: --only needs a step name; see --list" >&2
        exit 2
      fi
      if [[ " $ALL_STEPS " != *" $1 "* ]]; then
        echo "check.sh: unknown step: $1" >&2
        usage >&2
        exit 2
      fi
      case " $selected " in
        *" $1 "*) ;; # already selected; keep it once
        *) selected="${selected:+$selected }$1" ;;
      esac
      ran_all=0
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *)
      echo "check.sh: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
  shift
done

if (( ran_all )); then
  selected="$ALL_STEPS"
fi

# Always execute in the canonical order, whatever order --only was given in, so
# `--only nextest --only micro-exes` cannot build the fixtures after the tests.
for step in $ALL_STEPS; do
  case " $selected " in
    *" $step "*)
      step_header "$step"
      run_step "$step"
      ;;
  esac
done

if (( ran_all )); then
  echo "=== all checks passed ==="
else
  echo "=== selected steps passed: $selected ==="
fi
