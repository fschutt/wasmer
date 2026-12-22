// Copy-on-write fork: every process sees the memory as it was at its fork,
// and no write is lost, also when a thread writes during the forks.
//
//   rounds   6 forks of a 32 MiB heap; the parent writes after each fork,
//            the child checks its snapshot, writes its own pages, and one
//            child forks a grandchild
//   grow     the parent grows its memory between two forks
//   threads  a thread increments counters on many pages while the main
//            thread forks 30 times: the parent may lose no increment (the
//            engine copies eagerly then; a copy-on-write remap would lose
//            the writes made during it)
//
// Prints one line ending in "ok" and exits 0, or names the first mismatch
// and exits non-zero.
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#define MIB (1024 * 1024)
#define PAGE 4096

static unsigned char pat(size_t page, int round) {
  return (unsigned char)(page * 31 + round * 7 + 1);
}

// Each page of `buf` holds pat(page, round[page]) in every byte.
static unsigned char *buf;
static int *round_of;
static size_t pages;

static void fill(size_t page, int round) {
  memset(buf + page * PAGE, pat(page, round), PAGE);
  round_of[page] = round;
}

// The first page whose bytes do not match round_of, or -1.
static long first_bad(void) {
  for (size_t p = 0; p < pages; p++) {
    unsigned char want = pat(p, round_of[p]);
    const unsigned char *at = buf + p * PAGE;
    for (size_t i = 0; i < PAGE; i += 509) {
      if (at[i] != want) return (long)p;
    }
    if (at[PAGE - 1] != want) return (long)p;
  }
  return -1;
}

static int wait_for(pid_t pid) {
  int st = 0;
  if (waitpid(pid, &st, 0) != pid) return 200;
  return WIFEXITED(st) ? WEXITSTATUS(st) : 201;
}

static int setup(size_t mib) {
  pages = mib * MIB / PAGE;
  buf = malloc(pages * PAGE);
  round_of = calloc(pages, sizeof(int));
  if (!buf || !round_of) return 1;
  for (size_t p = 0; p < pages; p++) fill(p, 0);
  return 0;
}

// The child of round `r`: wait until the parent has written, check the
// snapshot, write own pages, check again. Round 3 forks a grandchild.
static int child(int r, int ready) {
  char c;
  if (read(ready, &c, 1) != 1) return 10;
  long bad = first_bad();
  if (bad >= 0) {
    printf("round %d: the child sees page %ld changed after its fork\n", r, bad);
    return 11;
  }
  for (size_t p = r % 3; p < pages; p += 3) fill(p, 100 + r);
  if ((bad = first_bad()) >= 0) {
    printf("round %d: the child's own write is lost on page %ld\n", r, bad);
    return 12;
  }
  if (r == 3) {
    pid_t g = fork();
    if (g < 0) return 13;
    if (g == 0) {
      if ((bad = first_bad()) >= 0) {
        printf("grandchild: page %ld differs from the child's\n", bad);
        _exit(14);
      }
      for (size_t p = 0; p < pages; p += 5) fill(p, 200);
      _exit(first_bad() < 0 ? 0 : 15);
    }
    int code = wait_for(g);
    if (code) return code;
    if ((bad = first_bad()) >= 0) {
      printf("round 3: the grandchild's write reached the child (page %ld)\n", bad);
      return 16;
    }
  }
  return 0;
}

static int rounds(void) {
  if (setup(32)) return 1;
  for (int r = 1; r <= 6; r++) {
    int fds[2];
    if (pipe(fds)) return 2;
    pid_t pid = fork();
    if (pid < 0) return 3;
    if (pid == 0) {
      close(fds[1]);
      _exit(child(r, fds[0]));
    }
    close(fds[0]);
    // Dirty a different stripe each round: the next fork layers it.
    for (size_t p = r % 4; p < pages; p += 4) fill(p, r);
    if (write(fds[1], "x", 1) != 1) return 4;
    close(fds[1]);
    int code = wait_for(pid);
    if (code) {
      printf("round %d: the child exited %d\n", r, code);
      return 5;
    }
    long bad = first_bad();
    if (bad >= 0) {
      printf("round %d: the parent's page %ld changed (the child's write?)\n", r, bad);
      return 6;
    }
  }
  printf("cow fork rounds ok\n");
  return 0;
}

static int grow(void) {
  if (setup(8)) return 1;
  pid_t pid = fork();
  if (pid < 0) return 2;
  if (pid == 0) _exit(first_bad() < 0 ? 0 : 3);
  if (wait_for(pid)) return 4;
  // Grow the memory by at least 64 MiB, then fork again.
  unsigned char *more = malloc(64 * MIB);
  if (!more) return 5;
  for (size_t i = 0; i < 64 * MIB; i += PAGE) more[i] = (unsigned char)(i / PAGE);
  for (size_t p = 0; p < pages; p += 2) fill(p, 1);
  pid = fork();
  if (pid < 0) return 6;
  if (pid == 0) {
    for (size_t i = 0; i < 64 * MIB; i += PAGE) {
      if (more[i] != (unsigned char)(i / PAGE)) _exit(7);
    }
    more[0] = 99;
    _exit(first_bad() < 0 ? 0 : 8);
  }
  int code = wait_for(pid);
  if (code) {
    printf("grow: the child exited %d\n", code);
    return 9;
  }
  if (more[0] != 0 || first_bad() >= 0) {
    printf("grow: the parent's memory changed\n");
    return 10;
  }
  printf("cow fork grow ok\n");
  return 0;
}

// One counter on each of COUNTERS pages.
#define COUNTERS 2048
static _Atomic uint32_t *counters;
static atomic_int stop;

static void *bump(void *arg) {
  (void)arg;
  uint64_t done = 0;
  while (!atomic_load(&stop)) {
    for (size_t i = 0; i < COUNTERS; i++) {
      atomic_fetch_add(&counters[i * (PAGE / 4)], 1);
    }
    done += COUNTERS;
  }
  uint64_t *out = malloc(sizeof *out);
  if (out) *out = done;
  return out;
}

static int threads(void) {
  if (setup(8)) return 1;
  counters = calloc(COUNTERS, PAGE);
  if (!counters) return 2;
  pthread_t t;
  if (pthread_create(&t, NULL, bump, NULL)) return 3;
  for (int f = 0; f < 30; f++) {
    pid_t pid = fork();
    if (pid < 0) return 4;
    if (pid == 0) _exit(first_bad() < 0 ? 0 : 5);
    int code = wait_for(pid);
    if (code) {
      printf("threads: fork %d: the child exited %d\n", f, code);
      return 6;
    }
    usleep(2000);
  }
  atomic_store(&stop, 1);
  uint64_t *done = NULL;
  if (pthread_join(t, (void **)&done) || !done) return 7;
  uint64_t sum = 0;
  for (size_t i = 0; i < COUNTERS; i++) sum += counters[i * (PAGE / 4)];
  if (sum != *done) {
    printf("threads: %llu increments, the counters hold %llu: writes were lost\n",
           (unsigned long long)*done, (unsigned long long)sum);
    return 8;
  }
  printf("cow fork threads ok\n");
  return 0;
}

int main(int argc, char **argv) {
  setvbuf(stdout, NULL, _IONBF, 0);
  if (argc < 2) return 100;
  if (!strcmp(argv[1], "rounds")) return rounds();
  if (!strcmp(argv[1], "grow")) return grow();
  if (!strcmp(argv[1], "threads")) return threads();
  return 100;
}
