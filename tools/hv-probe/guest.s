// Guest side of the Hypervisor.framework probes (runs at EL1 inside the VM).
// hvc #1 = done, hvc #2 = wake the server, hvc #3 = host sleeps 1 ms.
.text
.align 2
.globl _g_exit, _g_exit_end, _g_call, _g_call_end, _g_post, _g_post_end
.globl _g_chase, _g_chase_end, _g_write, _g_write_end, _g_read, _g_read_end
.globl _g_park, _g_park_end, _g_tlbi, _g_tlbi_end

_g_tlbi:                      // after a change of the tables
   tlbi vmalle1
   dsb ish
   isb
   hvc #1
_g_tlbi_end:

_g_exit:                      // x0 = iterations: one VM exit each
1: hvc #0
   subs x0, x0, #1
   b.ne 1b
   hvc #1
_g_exit_end:

_g_call:                      // x0 = n, x1 = request, x2 = response
   mov x3, #0
1: add x3, x3, #1
   stlr x3, [x1]
2: ldar x4, [x2]
   cmp x4, x3
   b.ne 2b
   cmp x3, x0
   b.lo 1b
   hvc #1
_g_call_end:

_g_post:                      // x0 = n, x1 = ring (4096 x 64 B), x2 = consumed
   mov x3, #0
1: add x3, x3, #1
   and x5, x3, #4095
   add x6, x1, x5, lsl #6
   stp x3, x3, [x6, #8]
   stp x3, x3, [x6, #24]
3: ldar x4, [x2]              // wait only when the ring is nearly full
   sub x7, x3, x4
   cmp x7, #4000
   b.hi 3b
   stlr x3, [x6]
   cmp x3, x0
   b.lo 1b
   hvc #1
_g_post_end:

_g_chase:                     // x0 = steps, x1 = base: dependent random loads
   mov x2, #0
1: ldr x2, [x1, x2]
   subs x0, x0, #1
   b.ne 1b
   hvc #1
_g_chase_end:

_g_write:                     // x0 = n, x1 = &data, x2 = &flag (no barriers)
   mov x3, #0
1: add x3, x3, #1
   str x3, [x1]
   str x3, [x2]
   cmp x3, x0
   b.lo 1b
   hvc #1
_g_write_end:

_g_read:                      // counts "new flag, old data" into [x7]
   mov x4, #0
1: ldr x5, [x2]
   ldr x6, [x1]
   cmp x6, x5
   cinc x4, x4, lo
   cmp x5, x0
   b.lo 1b
   str x4, [x7]
   hvc #1
_g_read_end:

_g_park:                      // x0 = n, x1 = req, x2 = resp, x7 = awake flag,
   mov x3, #0                 // x8 = result (timer ticks), x9 = sleep first
1: add x3, x3, #1
   cbz x9, 2f
   hvc #3
2: isb
   mrs x10, cntvct_el0
   stlr x3, [x1]
   dmb ish                    // order the request before reading "awake"
   ldar x11, [x7]
   cbnz x11, 3f
   hvc #2
3: ldar x4, [x2]
   cmp x4, x3
   b.ne 3b
   isb
   mrs x11, cntvct_el0
   sub x11, x11, x10
   add x12, x12, x11
   cmp x3, x0
   b.lo 1b
   str x12, [x8]
   hvc #1
_g_park_end:
