// Costs and guarantees of running translated code inside a Hypervisor.framework
// VM. See run.sh. Usage: probe [4k]   (4k: 4 KiB intermediate-physical granule)
#include <Hypervisor/Hypervisor.h>
#include <dispatch/dispatch.h>
#include <libkern/OSCacheControl.h>
#include <mach/mach.h>
#include <mach/mach_time.h>
#include <pthread.h>
#include <pthread/qos.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

#define EXT(n) extern char g_##n[], g_##n##_end[];
EXT(exit) EXT(call) EXT(post) EXT(chase) EXT(write) EXT(read) EXT(park) EXT(tlbi)
#define CHECK(x) do { hv_return_t r_ = (x); if (r_) { printf("%s -> 0x%x\n", #x, r_); exit(1); } } while (0)

enum { MEM = 128u << 20, CODE = 0x10000, CODE2 = 0x14000, REQ = 0x40000, RESP = 0x40100,
       AWAKE = 0x40200, RESULT = 0x40300, MSG_DATA = 0x44000, MSG_FLAG = 0x48000,
       RING = 0x100000, TABLES = 0x200000, DATA = 0x1000000, DATA_SIZE = 64u << 20 };
static char *mem;
static _Atomic int stop;
static uint64_t total;
static dispatch_semaphore_t wake;
static double server_cpu_us, server_wall_us;

static double to_ns(uint64_t ticks) {
  mach_timebase_info_data_t t; mach_timebase_info(&t);
  return (double)ticks * t.numer / t.denom;
}
static _Atomic uint64_t *word(uint64_t at) { return (void *)(mem + at); }

// Identity map of the first 128 MiB through four levels: 4 KiB pages, or 2 MiB
// blocks from DATA on.
static void build_tables(int blocks) {
  uint64_t *l0 = (void *)(mem + TABLES), *l1 = l0 + 512, *l2 = l1 + 512, *l3 = l2 + 512;
  memset(l0, 0, 4096 * (3 + 64));
  l0[0] = (uint64_t)(TABLES + 0x1000) | 3;
  l1[0] = (uint64_t)(TABLES + 0x2000) | 3;
  for (int i = 0; i < 64; i++) l2[i] = (uint64_t)(TABLES + 0x3000 + i * 0x1000) | 3;
  for (uint64_t page = 0; page < MEM / 4096; page++)
    l3[page] = page * 4096 | 3 | (3ull << 8) | (1ull << 10);  // page, inner shareable, AF
  for (uint64_t i = DATA >> 21; blocks && i < MEM >> 21; i++)
    l2[i] = i << 21 | 1 | (3ull << 8) | (1ull << 10);
}

typedef struct { hv_vcpu_t cpu; hv_vcpu_exit_t *exit; } Vcpu;
static Vcpu open_cpu(uint64_t pc, int tso) {
  Vcpu v; CHECK(hv_vcpu_create(&v.cpu, &v.exit, NULL));
  CHECK(hv_vcpu_set_sys_reg(v.cpu, HV_SYS_REG_MAIR_EL1, 0xff));
  // 4 KiB granule, 48-bit VA, write-back inner shareable, TTBR1 off, 40-bit PA.
  CHECK(hv_vcpu_set_sys_reg(v.cpu, HV_SYS_REG_TCR_EL1,
      16ull | (1ull << 8) | (1ull << 10) | (3ull << 12) | (1ull << 23) | (2ull << 32)));
  CHECK(hv_vcpu_set_sys_reg(v.cpu, HV_SYS_REG_TTBR0_EL1, TABLES));
  uint64_t r; CHECK(hv_vcpu_get_sys_reg(v.cpu, HV_SYS_REG_SCTLR_EL1, &r));
  CHECK(hv_vcpu_set_sys_reg(v.cpu, HV_SYS_REG_SCTLR_EL1, r | 1 | (1 << 2) | (1 << 12)));
  CHECK(hv_vcpu_get_sys_reg(v.cpu, HV_SYS_REG_ACTLR_EL1, &r));
  CHECK(hv_vcpu_set_sys_reg(v.cpu, HV_SYS_REG_ACTLR_EL1, tso ? r | 2 : r & ~2ull));
  CHECK(hv_vcpu_set_reg(v.cpu, HV_REG_PC, pc));
  CHECK(hv_vcpu_set_reg(v.cpu, HV_REG_CPSR, 0x3c5 | (1u << 12)));  // EL1h, SSBS
  return v;
}
static void set(Vcpu v, int reg, uint64_t value) { CHECK(hv_vcpu_set_reg(v.cpu, HV_REG_X0 + reg, value)); }
static void load(uint64_t at, const char *from, const char *to) {
  memcpy(mem + at, from, to - from);
  sys_icache_invalidate(mem + at, to - from);
}
static void finish(Vcpu v) {  // run until hvc #1, serving the other hypercalls
  for (;;) {
    CHECK(hv_vcpu_run(v.cpu));
    if (v.exit->reason != HV_EXIT_REASON_EXCEPTION) continue;
    uint64_t s = v.exit->exception.syndrome;
    if ((s >> 26) != 0x16) {
      uint64_t pc; hv_vcpu_get_reg(v.cpu, HV_REG_PC, &pc);
      printf("unexpected exception: syndrome 0x%llx pc 0x%llx\n", s, pc);
      exit(1);
    }
    if ((s & 0xffff) == 1) return;
    if ((s & 0xffff) == 2) dispatch_semaphore_signal(wake);
    if ((s & 0xffff) == 3) usleep(1000);
  }
}

static void *serve_call(void *unused) {
  pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
  for (uint64_t seen = 0; seen < total && !stop;) {
    uint64_t v = atomic_load_explicit(word(REQ), memory_order_acquire);
    if (v != seen) { seen = v; atomic_store_explicit(word(RESP), v, memory_order_release); }
  }
  return unused;
}
static void *serve_post(void *unused) {
  pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
  for (uint64_t n = 1; n <= total && !stop; n++) {
    while (atomic_load_explicit(word(RING + (n & 4095) * 64), memory_order_acquire) != n && !stop) {}
    atomic_store_explicit(word(RESP), n, memory_order_release);
  }
  return unused;
}
// Spin for 50 us after the last request, then sleep until the guest wakes us.
static void *serve_park(void *unused) {
  pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
  uint64_t begun = mach_absolute_time(), last = begun, seen = 0;
  while (seen < total && !stop) {
    uint64_t v = atomic_load_explicit(word(REQ), memory_order_acquire);
    if (v != seen) {
      seen = v;
      atomic_store_explicit(word(RESP), v, memory_order_release);
      last = mach_absolute_time();
    } else if (to_ns(mach_absolute_time() - last) > 50000) {
      atomic_store(word(AWAKE), 0);
      if (atomic_load(word(REQ)) == seen && !stop) dispatch_semaphore_wait(wake, DISPATCH_TIME_FOREVER);
      atomic_store(word(AWAKE), 1);
      last = mach_absolute_time();
    }
  }
  thread_basic_info_data_t info; mach_msg_type_number_t count = THREAD_BASIC_INFO_COUNT;
  thread_info(mach_thread_self(), THREAD_BASIC_INFO, (thread_info_t)&info, &count);
  server_cpu_us = (info.user_time.seconds + info.system_time.seconds) * 1e6
                  + info.user_time.microseconds + info.system_time.microseconds;
  server_wall_us = to_ns(mach_absolute_time() - begun) / 1000;
  return unused;
}

static double timed(const char *from, const char *to, uint64_t n, uint64_t x1, uint64_t x2,
                    void *(*server)(void *)) {
  memset(mem + REQ, 0, 0x400);
  memset(mem + RING, 0, 4096 * 64);
  total = n; stop = 0;
  load(CODE, from, to);
  Vcpu v = open_cpu(CODE, 1);
  set(v, 0, n); set(v, 1, x1); set(v, 2, x2);
  pthread_t t; if (server) pthread_create(&t, 0, server, 0);
  uint64_t start = mach_absolute_time();
  finish(v);
  double ns = to_ns(mach_absolute_time() - start);
  stop = 1; if (server) pthread_join(t, 0);
  hv_vcpu_destroy(v.cpu);
  return ns;
}

static void parked_call(int sleep_first, uint64_t n) {
  memset(mem + REQ, 0, 0x400);
  atomic_store(word(AWAKE), 1);
  total = n; stop = 0;
  wake = dispatch_semaphore_create(0);
  load(CODE, g_park, g_park_end);
  Vcpu v = open_cpu(CODE, 1);
  set(v, 0, n); set(v, 1, REQ); set(v, 2, RESP); set(v, 7, AWAKE); set(v, 8, RESULT);
  set(v, 9, sleep_first); set(v, 12, 0);
  pthread_t t; pthread_create(&t, 0, serve_park, 0);
  finish(v);
  stop = 1; dispatch_semaphore_signal(wake); pthread_join(t, 0);
  hv_vcpu_destroy(v.cpu);
  printf("  spin-then-park, %-22s %7.0f ns per call, server CPU %3.0f %% of wall\n",
         sleep_first ? "after 1 ms idle:" : "back to back:",
         to_ns(*word(RESULT)) / n, 100 * server_cpu_us / server_wall_us);
}

// ── message-passing litmus test ─────────────────────────────────────────
typedef struct { int reader, tso; uint64_t n; } Side;
static _Atomic int ready;
static void *litmus_side(void *p) {
  Side *s = p;
  Vcpu v = open_cpu(s->reader ? CODE2 : CODE, s->tso);
  set(v, 0, s->n); set(v, 1, MSG_DATA); set(v, 2, MSG_FLAG); set(v, 7, RESULT);
  atomic_fetch_add(&ready, 1);
  while (atomic_load(&ready) < 2) {}
  finish(v);
  hv_vcpu_destroy(v.cpu);
  return 0;
}
static uint64_t litmus(int tso) {
  uint64_t seen = 0;
  for (int round = 0; round < 5; round++) {
    *word(MSG_DATA) = 0; *word(MSG_FLAG) = 0; *word(RESULT) = 0; ready = 0;
    load(CODE, g_write, g_write_end); load(CODE2, g_read, g_read_end);
    Side w = {0, tso, 20000000}, r = {1, tso, 20000000};
    pthread_t a, b; pthread_create(&b, 0, litmus_side, &r); pthread_create(&a, 0, litmus_side, &w);
    pthread_join(a, 0); pthread_join(b, 0);
    seen += *word(RESULT);
  }
  return seen;
}

int main(int argc, char **argv) {
  pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
  int small = argc > 1 && !strcmp(argv[1], "4k");
  hv_vm_config_t config = hv_vm_config_create();
  uint32_t max_ipa = 0; hv_vm_config_get_max_ipa_size(&max_ipa);
  if (small) CHECK(hv_vm_config_set_ipa_granule(config, HV_IPA_GRANULE_4KB));
  CHECK(hv_vm_create(config));
  printf("IPA granule %s, max IPA size %u bits\n", small ? "4 KiB" : "16 KiB (default)", max_ipa);
  mem = mmap(0, MEM, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
  CHECK(hv_vm_map(mem, 0, MEM, HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));

  // One random cycle over 64 B nodes: every load depends on the previous one.
  uint64_t nodes = DATA_SIZE / 64, *order = malloc(nodes * sizeof *order), seed = 12345;
  for (uint64_t i = 0; i < nodes; i++) order[i] = i;
  for (uint64_t i = nodes - 1; i > 0; i--) {
    seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17;
    uint64_t j = seed % i, t = order[i]; order[i] = order[j]; order[j] = t;
  }
  for (uint64_t i = 0; i < nodes; i++) *word(DATA + order[i] * 64) = order[(i + 1) % nodes] * 64;
  for (int round = 0; round < 6; round++) {
    uint64_t steps = 4000000;
    int blocks = round % 2;
    build_tables(blocks);
    timed(g_tlbi, g_tlbi_end, 0, 0, 0, 0);
    double in_vm = timed(g_chase, g_chase_end, steps, DATA, 0, 0) / steps;
    uint64_t n = steps, p = 0, base = (uint64_t)(mem + DATA), start = mach_absolute_time();
    __asm__ volatile("1: ldr %1, [%2, %1]\n subs %0, %0, #1\n b.ne 1b" : "+r"(n), "+r"(p) : "r"(base) : "cc", "memory");
    double native = to_ns(mach_absolute_time() - start) / steps;
    printf("  64 MiB random chase: in VM %.1f ns per load with %s, native %.1f ns\n", in_vm,
           blocks ? "2M blocks" : "4K pages", native);
  }
  printf("  exit and re-enter:        %6.0f ns\n", timed(g_exit, g_exit_end, 200000, 0, 0, 0) / 200000);
  printf("  call, server spinning:    %6.0f ns\n", timed(g_call, g_call_end, 1000000, REQ, RESP, serve_call) / 1000000);
  printf("  one-way post:             %6.1f ns\n", timed(g_post, g_post_end, 4000000, RING, RESP, serve_post) / 4000000);
  parked_call(0, 200000);
  parked_call(1, 500);
  printf("  litmus, 5 x 20M messages: reorderings seen with TSO off %llu, with TSO on %llu\n",
         litmus(0), litmus(1));
  return 0;
}
