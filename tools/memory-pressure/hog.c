// Takes host memory until macOS is short of it, and keeps using it, so that the
// memory of other processes is compressed and swapped.
//
//   hog <most MiB> <seconds> <least free disk, GiB>
//
// It gives memory back at the "critical" level, and stops when the disk (which
// holds the swap files) has less room than asked.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/sysctl.h>
#include <time.h>
#include <unistd.h>

#define CHUNK (128ul << 20)

int main(int argc, char **argv) {
  if (argc != 4) return 2;
  size_t most = strtoul(argv[1], 0, 10) / 128, have = 0;
  time_t end = time(0) + atoi(argv[2]);
  uint64_t least = strtoull(argv[3], 0, 10) << 30, x = 88172645463325252ull;
  uint64_t **chunks = calloc(most, sizeof *chunks);
  while (time(0) < end) {
    int level = 0;
    struct statfs disk;
    size_t size = sizeof level;
    sysctlbyname("kern.memorystatus_vm_pressure_level", &level, &size, 0, 0);
    if (statfs("/System/Volumes/VM", &disk) || (uint64_t)disk.f_bavail * disk.f_bsize < least) {
      fprintf(stderr, "hog: stopped, the disk is too full\n");
      return 1;
    }
    if (level >= 4) {
      for (int i = 0; i < 8 && have; i++) munmap(chunks[--have], CHUNK);
      sleep(1);
    } else if (have < most) {
      uint64_t *c = mmap(0, CHUNK, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
      if (c == MAP_FAILED) return 1;
      // Half of each page is random, so that it compresses to about half.
      for (size_t i = 0; i < CHUNK / 8; i++) {
        x ^= x << 13, x ^= x >> 7, x ^= x << 17;
        c[i] = i & 1024 ? x : 1;
      }
      chunks[have++] = c;
    } else {
      // Use every page again, so that it is the others that look idle.
      for (size_t k = 0; k < have && time(0) < end; k++)
        for (size_t i = 0; i < CHUNK / 8; i += 2048) chunks[k][i]++;
      usleep(200000);
    }
  }
  return 0;
}
