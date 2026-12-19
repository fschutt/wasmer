//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: anon child->parent SHARED
//#ExpectedStdout: anon parent->child live SHARED
//#ExpectedStdout: semaphore handoff ok
//#ExpectedStdout: file child->parent SHARED
//#ExpectedStdout: unshare leaves the child its pages
//#SkipEngine:V8:shared page ranges need the sys backend
//#UnixOnly:true

// MAP_SHARED memory stays shared between a process and its fork child.
//
// WASIX mmap is emulated in libc inside linear memory, so the engine
// only learns that a mapping is shared when libc calls memory_share.
// Until wasix-libc's mmap does that itself, this program makes the call
// right after mmap, the way the libc patch will. Built with
// -DNO_SHARE_CALL it is a plain program (no import of memory_share),
// which shows what an unpatched libc gets: NOT-SHARED.

#include <errno.h>
#include <fcntl.h>
#include <semaphore.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define LEN 65536

#ifndef NO_SHARE_CALL
__attribute__((import_module("wasix_32v1"), import_name("memory_share"))) int
__wasix_memory_share(void* addr, size_t len);
__attribute__((import_module("wasix_32v1"), import_name("memory_unshare"))) int
__wasix_memory_unshare(void* addr, size_t len);
#endif

static int failures = 0;

static void fail(const char* what) {
  printf("%s\n", what);
  failures++;
}

static void* map_shared(int fd) {
  int flags = MAP_SHARED | (fd < 0 ? MAP_ANONYMOUS : 0);
  void* p = mmap(NULL, LEN, PROT_READ | PROT_WRITE, flags, fd, 0);
  if (p == MAP_FAILED) {
    printf("mmap failed: %s\n", strerror(errno));
    exit(2);
  }
#ifndef NO_SHARE_CALL
  int err = __wasix_memory_share(p, LEN);
  if (err != 0) {
    printf("memory_share failed: errno %d\n", err);
    exit(3);
  }
#endif
  return p;
}

static void nap_ms(long ms) {
  struct timespec t = {ms / 1000, (ms % 1000) * 1000000L};
  while (nanosleep(&t, &t) != 0 && errno == EINTR) {
  }
}

static pid_t fork_or_die(void) {
  pid_t c;
  do {
    c = fork();
  } while (c < 0 && errno == EINTR);
  if (c < 0) {
    printf("fork failed: %s\n", strerror(errno));
    exit(2);
  }
  return c;
}

// The child's exit code, or -1.
static int reap(pid_t c) {
  int st = 0;
  pid_t r;
  do {
    r = waitpid(c, &st, 0);
  } while (r < 0 && errno == EINTR);
  if (r != c || !WIFEXITED(st)) return -1;
  return WEXITSTATUS(st);
}

// Poll for up to 4 s until *word == want.
static int await_word(volatile int* word, int want) {
  for (int i = 0; i < 400; i++) {
    if (*word == want) return 1;
    nap_ms(10);
  }
  return 0;
}

struct handoff {
  sem_t to_child;
  sem_t to_parent;
  volatile int value;
};

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  signal(SIGCHLD, SIG_DFL);

  // 1. anon: the child writes, the parent reads after waitpid.
  volatile int* p = map_shared(-1);
  p[0] = 1;
  pid_t c = fork_or_die();
  if (c == 0) {
    p[0] = 42;
    _exit(0);
  }
  reap(c);
  if (p[0] == 42)
    printf("anon child->parent SHARED\n");
  else
    fail("anon child->parent NOT-SHARED");

  // 2. anon: the parent writes while the child polls.
  p[3] = 0;
  c = fork_or_die();
  if (c == 0) _exit(await_word(&p[3], 5) ? 0 : 4);
  nap_ms(100);
  p[3] = 5;
  if (reap(c) == 0)
    printf("anon parent->child live SHARED\n");
  else
    fail("anon parent->child live NOT-SHARED");

  // 3. Process-shared semaphores in the shared range (what PostgreSQL's
  // backends block on): futex_wait in one process, futex_wake in the other.
  struct handoff* h = map_shared(-1);
  if (sem_init(&h->to_child, 1, 0) != 0 || sem_init(&h->to_parent, 1, 0) != 0) {
    printf("sem_init failed: %s\n", strerror(errno));
    return 2;
  }
  h->value = 0;
  c = fork_or_die();
  if (c == 0) {
    while (sem_wait(&h->to_child) != 0 && errno == EINTR) {
    }
    if (h->value != 100) _exit(5);
    h->value = 200;
    sem_post(&h->to_parent);
    _exit(0);
  }
  nap_ms(200);  // the child is asleep in sem_wait by now
  h->value = 100;
  sem_post(&h->to_child);
  struct timespec deadline;
  clock_gettime(CLOCK_REALTIME, &deadline);
  deadline.tv_sec += 5;
  int r;
  while ((r = sem_timedwait(&h->to_parent, &deadline)) != 0 && errno == EINTR) {
  }
  if (r == 0 && h->value == 200 && reap(c) == 0) {
    printf("semaphore handoff ok\n");
  } else {
    printf("semaphore handoff failed: %s, value %d\n", r == 0 ? "woken" : strerror(errno),
           h->value);
    failures++;
    kill(c, SIGKILL);
    reap(c);
  }

  // 4. A file mapping (MAP_SHARED of a file): the child writes, the
  // parent reads after waitpid.
  int fd = open("/data/shared-mmap-fork.bin", O_RDWR | O_CREAT | O_TRUNC, 0600);
  if (fd < 0 || ftruncate(fd, LEN) != 0 || pwrite(fd, "file0", 5, 0) != 5) {
    printf("file setup failed: %s\n", strerror(errno));
    return 2;
  }
  volatile char* q = map_shared(fd);
  c = fork_or_die();
  if (c == 0) {
    if (memcmp((const char*)q, "file0", 5) != 0) _exit(6);
    q[100] = 77;
    _exit(0);
  }
  if (reap(c) == 0 && q[100] == 77)
    printf("file child->parent SHARED\n");
  else
    fail("file child->parent NOT-SHARED");

  // 5. munmap in the parent (memory_unshare) gives the parent private
  // pages; the child keeps the shared object.
  volatile int* u = map_shared(-1);
  u[0] = 5;
  p[10] = 0;
  c = fork_or_die();
  if (c == 0) {
    if (!await_word(&p[10], 1)) _exit(4);
    if (u[1] != 0 || u[0] != 5) _exit(7);
    u[2] = 3;
    _exit(0);
  }
#ifndef NO_SHARE_CALL
  if (__wasix_memory_unshare((void*)u, LEN) != 0) fail("memory_unshare failed");
#endif
  u[1] = 1;   // private now: the child must not see it
  p[10] = 1;  // still shared: tells the child to look
  int code = reap(c);
  if (code == 0 && u[2] == 0 && u[0] == 0)
    printf("unshare leaves the child its pages\n");
  else
    printf("unshare failed: child exit %d, u[0] %d, u[2] %d\n", code, u[0], u[2]), failures++;

  return failures ? 1 : 0;
}
