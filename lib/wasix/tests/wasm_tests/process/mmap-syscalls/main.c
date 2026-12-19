//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: placement: a freed range is reused
//#ExpectedStdout: shared: child->parent ok
//#ExpectedStdout: shared: semaphore handoff ok
//#ExpectedStdout: shared: munmap gives zero pages
//#ExpectedStdout: private: fork child has its own copy
//#ExpectedStdout: fixed: replaces a shared range with private zero pages
//#ExpectedStdout: fixed: noreplace over a mapping is refused
//#ExpectedStdout: madvise: DONTNEED zeroes private pages
//#ExpectedStdout: errors: ok
//#SkipEngine:V8:memory objects need the sys backend
//#UnixOnly:true

// The engine's mmap syscalls (wasix_32v1 mmap, munmap, mprotect, msync,
// madvise), called directly: the wasix-libc that calls them is v2 PR 6.

#include <semaphore.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <wasi/api.h>

#define PAGE 65536u
#define PROT_RW 3u
#define M_SHARED 0x01u
#define M_PRIVATE 0x02u
#define M_FIXED 0x10u
#define M_ANON 0x20u
#define M_FIXED_NOREPLACE 0x100000u
#define ADV_DONTNEED 4u

__attribute__((import_module("wasix_32v1"), import_name("mmap"))) int32_t
wx_mmap(void* addr, size_t len, uint32_t prot, uint32_t flags, uint32_t fd, uint64_t offset,
        void** ret);
__attribute__((import_module("wasix_32v1"), import_name("munmap"))) int32_t
wx_munmap(void* addr, size_t len);
__attribute__((import_module("wasix_32v1"), import_name("mprotect"))) int32_t
wx_mprotect(void* addr, size_t len, uint32_t prot);
__attribute__((import_module("wasix_32v1"), import_name("msync"))) int32_t
wx_msync(void* addr, size_t len, uint32_t flags);
__attribute__((import_module("wasix_32v1"), import_name("madvise"))) int32_t
wx_madvise(void* addr, size_t len, uint32_t advice);

static int failures = 0;

static void check(int ok, const char* what) {
  if (ok) {
    printf("%s\n", what);
  } else {
    printf("FAILED %s\n", what);
    failures++;
  }
}

static unsigned char* map(size_t len, uint32_t flags) {
  void* p = NULL;
  int32_t err = wx_mmap(NULL, len, PROT_RW, flags | M_ANON, (uint32_t)-1, 0, &p);
  if (err != 0) {
    printf("mmap failed: errno %d\n", err);
    exit(2);
  }
  return p;
}

static int wait_child(pid_t pid) {
  int st = 0;
  if (waitpid(pid, &st, 0) != pid) return 200;
  return WIFEXITED(st) ? WEXITSTATUS(st) : 201;
}

static void shared(void) {
  unsigned char* p = map(2 * PAGE, M_SHARED);
  p[0] = 1;
  pid_t pid = fork();
  if (pid == 0) {
    p[0] = 42;
    p[PAGE + 1] = 43;
    _exit(p[0] == 42 ? 0 : 1);
  }
  int code = wait_child(pid);
  check(code == 0 && p[0] == 42 && p[PAGE + 1] == 43, "shared: child->parent ok");

  // A process-shared semaphore in the mapping: the futex word is keyed by
  // the object, so the child's post wakes the parent.
  sem_t* sem = (sem_t*)(p + 64);
  sem_init(sem, 1, 0);
  pid = fork();
  if (pid == 0) {
    struct timespec t = {0, 100000000};
    nanosleep(&t, NULL);
    p[2] = 7;
    sem_post(sem);
    _exit(0);
  }
  struct timespec until;
  clock_gettime(CLOCK_REALTIME, &until);
  until.tv_sec += 10;
  int got = sem_timedwait(sem, &until);
  code = wait_child(pid);
  check(got == 0 && p[2] == 7 && code == 0, "shared: semaphore handoff ok");

  check(wx_munmap(p, 2 * PAGE) == 0 && p[0] == 0 && p[PAGE + 1] == 0,
        "shared: munmap gives zero pages");
}

static void private_map(void) {
  unsigned char* p = map(PAGE, M_PRIVATE);
  p[10] = 5;
  pid_t pid = fork();
  if (pid == 0) {
    int ok = p[10] == 5;
    p[10] = 6;
    _exit(ok ? 0 : 1);
  }
  int code = wait_child(pid);
  check(code == 0 && p[10] == 5, "private: fork child has its own copy");
  wx_munmap(p, PAGE);
}

static void placement(void) {
  unsigned char* a = map(3 * PAGE, M_PRIVATE);
  wx_munmap(a, 3 * PAGE);
  unsigned char* b = map(2 * PAGE, M_SHARED);
  int fresh = b[0] == 0 && b[2 * PAGE - 1] == 0;
  check(b == a && fresh, "placement: a freed range is reused");
  wx_munmap(b, 2 * PAGE);
}

static void fixed(void) {
  unsigned char* p = map(2 * PAGE, M_SHARED);
  p[PAGE] = 9;
  void* q = NULL;
  int32_t err = wx_mmap(p + PAGE, PAGE, PROT_RW, M_PRIVATE | M_ANON | M_FIXED, (uint32_t)-1, 0, &q);
  pid_t pid = fork();
  if (pid == 0) {
    p[PAGE] = 1; // private now: the parent must not see it
    p[0] = 2;    // still shared
    _exit(0);
  }
  wait_child(pid);
  check(err == 0 && q == p + PAGE && p[PAGE] == 0 && p[0] == 2,
        "fixed: replaces a shared range with private zero pages");
  err = wx_mmap(p, PAGE, PROT_RW, M_SHARED | M_ANON | M_FIXED_NOREPLACE, (uint32_t)-1, 0, &q);
  check(err == __WASI_ERRNO_EXIST, "fixed: noreplace over a mapping is refused");
  wx_munmap(p, 2 * PAGE);
}

static void advise(void) {
  unsigned char* p = map(PAGE, M_PRIVATE);
  memset(p, 0xab, PAGE);
  int32_t err = wx_madvise(p, PAGE, ADV_DONTNEED);
  check(err == 0 && p[0] == 0 && p[PAGE - 1] == 0, "madvise: DONTNEED zeroes private pages");
  wx_munmap(p, PAGE);
}

static void errors(void) {
  void* q = NULL;
  int ok = 1;
  ok &= wx_mmap(NULL, PAGE, PROT_RW, M_SHARED, 3, 0, &q) == __WASI_ERRNO_NODEV;
  ok &= wx_mmap(NULL, 0, PROT_RW, M_SHARED | M_ANON, (uint32_t)-1, 0, &q) == __WASI_ERRNO_INVAL;
  ok &= wx_mmap((void*)4096, PAGE, PROT_RW, M_PRIVATE | M_ANON | M_FIXED, (uint32_t)-1, 0, &q) ==
        __WASI_ERRNO_INVAL;
  ok &= wx_munmap((void*)4096, PAGE) == __WASI_ERRNO_INVAL;
  ok &= wx_madvise(NULL, PAGE, 1000) == __WASI_ERRNO_INVAL;
  unsigned char* p = map(PAGE, M_PRIVATE);
  ok &= wx_mprotect(p, PAGE, 1) == 0;
  p[0] = 1; // protection is recorded, not enforced
  ok &= wx_msync(p, PAGE, 4) == 0;
  ok &= wx_msync(p, PAGE, 5) == __WASI_ERRNO_INVAL;
  wx_munmap(p, PAGE);
  check(ok, "errors: ok");
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  placement(); // first: no range is free yet
  shared();
  private_map();
  fixed();
  advise();
  errors();
  return failures == 0 ? 0 : 1;
}
