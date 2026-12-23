//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#FileSystems: host,inmemory,tmp
//#MappedDirectory: $temp:/locks
//#ExpectedStdout: waits ok

// What can happen to a program while it waits for a file lock (fd_flock, and
// fd_lock_range with SETLKW), as on Linux:
// - a signal whose handler has no SA_RESTART ends the wait with EINTR, one with
//   SA_RESTART does not;
// - the other threads go on, and their sleeps end in time;
// - another thread closes the fd: the lock does not stay behind, and SETLKW
//   answers EBADF;
// - the process ends: the lock does not stay behind either, also when it comes
//   free at that very moment.
// Another process holds the lock and does what it is told through a pipe.
// proc_sigaction is called directly, so any libc works.

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

struct wasix_file_lock {
  uint16_t type;
  uint16_t whence;
  uint32_t reserved0;
  int64_t start;
  int64_t len;
  uint32_t pid;
  uint32_t reserved1;
};
_Static_assert(sizeof(struct wasix_file_lock) == 32, "FileLock is 32 bytes");

__attribute__((import_module("wasix_32v1"), import_name("fd_lock_range")))
uint16_t wasix_fd_lock_range(int fd, uint32_t cmd, struct wasix_file_lock* lock);
__attribute__((import_module("wasix_32v1"), import_name("fd_flock")))
uint16_t wasix_fd_flock(int fd, uint32_t op);
__attribute__((import_module("wasix_32v1"), import_name("proc_sigaction")))
int wasix_sigaction(int sig, unsigned flags);

#define SIGACTION_HANDLER 1u
#define SIGACTION_RESTART 2u

#define WASI_ESUCCESS 0
#define WASI_EAGAIN 6
#define WASI_EBADF 8
#define WASI_EINTR 27

#define PATH "/locks/waits.lock"

enum kind { FLOCK, RANGE };
static const char* const names[] = {"flock", "range"};

static void fail(const char* what, enum kind kind, long got) {
  printf("FAIL %s, %s: got %ld (errno %d)\n", what, names[kind], got, errno);
  fflush(stdout);
  _exit(1);
}

static void expect(const char* what, enum kind kind, long got, long want) {
  if (got != want) {
    fail(what, kind, got);
  }
}

static int take(int fd, enum kind kind, int wait) {
  if (kind == FLOCK) {
    return wasix_fd_flock(fd, 2 | (wait ? 0 : 4));
  }
  struct wasix_file_lock l = {.type = 1};
  return wasix_fd_lock_range(fd, wait ? 2 : 1, &l);
}

static int give_back(int fd, enum kind kind) {
  if (kind == FLOCK) {
    return wasix_fd_flock(fd, 8);
  }
  struct wasix_file_lock l = {.type = 2};
  return wasix_fd_lock_range(fd, 1, &l);
}

static int open_file(void) {
  int fd = open(PATH, O_CREAT | O_RDWR, 0644);
  if (fd < 0) {
    fail("open", RANGE, fd);
  }
  return fd;
}

static void nap_ms(long ms) {
  struct timespec ts = {ms / 1000, (ms % 1000) * 1000 * 1000};
  nanosleep(&ts, NULL);
}

static double now_ms(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return ts.tv_sec * 1e3 + ts.tv_nsec / 1e6;
}

// The other process: 't' takes the lock if it is free, 'u' gives it back. It
// answers with the errno.
static int orders[2], answers[2];

static void holder(enum kind kind) {
  int fd = open_file();
  char order;
  while (read(orders[0], &order, 1) == 1 && order != 'q') {
    char answer = (char)(order == 't' ? take(fd, kind, 0) : give_back(fd, kind));
    if (write(answers[1], &answer, 1) != 1) {
      _exit(1);
    }
  }
  _exit(0);
}

static int tell(char order) {
  char answer = -1;
  if (write(orders[1], &order, 1) != 1 || read(answers[0], &answer, 1) != 1) {
    return -1;
  }
  return answer;
}

static volatile sig_atomic_t handled;
static void on_alarm(int sig) {
  (void)sig;
  handled++;
}

static void alarm_every_ms(long ms) {
  struct itimerval it;
  memset(&it, 0, sizeof it);
  it.it_interval.tv_usec = ms * 1000;
  it.it_value.tv_usec = ms * 1000;
  setitimer(ITIMER_REAL, &it, NULL);
}

static void handle_alarm(unsigned flags) {
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = on_alarm;
  sa.sa_flags = flags & SIGACTION_RESTART ? SA_RESTART : 0;
  if (sigaction(SIGALRM, &sa, NULL) != 0 || wasix_sigaction(SIGALRM, flags) != 0) {
    fail("sigaction", RANGE, -1);
  }
  handled = 0;
}

struct helper {
  int close_fd;  // or -1
  double slept_ms;
};

// Sleeps ten times 20 ms, closes an fd if it has to, and has the lock given back.
static void* help(void* arg) {
  struct helper* h = arg;
  double start = now_ms();
  for (int i = 0; i < 10; i++) {
    nap_ms(20);
  }
  h->slept_ms = now_ms() - start;
  if (h->close_fd >= 0) {
    close(h->close_fd);
    nap_ms(20);
  }
  tell('u');
  return NULL;
}

static void helped(struct helper* h, pthread_t* thread, int close_fd) {
  h->close_fd = close_fd;
  if (pthread_create(thread, NULL, help, h) != 0) {
    fail("pthread_create", RANGE, -1);
  }
}

static void signals(enum kind kind) {
  int fd = open_file();
  expect("the other takes it", kind, tell('t'), WASI_ESUCCESS);
  handle_alarm(SIGACTION_HANDLER);
  alarm_every_ms(60);
  int got = take(fd, kind, 1);
  alarm_every_ms(0);
  expect("a handler without SA_RESTART", kind, got, WASI_EINTR);
  if (handled < 1) {
    fail("the handler ran", kind, handled);
  }
  expect("the other still has it", kind, take(fd, kind, 0), WASI_EAGAIN);

  struct helper h;
  pthread_t thread;
  helped(&h, &thread, -1);
  handle_alarm(SIGACTION_HANDLER | SIGACTION_RESTART);
  alarm_every_ms(60);
  double start = now_ms();
  got = take(fd, kind, 1);
  double waited = now_ms() - start;
  alarm_every_ms(0);
  pthread_join(thread, NULL);
  expect("a handler with SA_RESTART", kind, got, WASI_ESUCCESS);
  if (handled < 1) {
    fail("the handler ran, and the wait went on", kind, handled);
  }
  if (waited < 150 || h.slept_ms < 195 || h.slept_ms > 5000) {
    fail("the sleeps of the other thread, ms", kind, (long)h.slept_ms);
  }
  expect("the other does not get it", kind, tell('t'), WASI_EAGAIN);
  close(fd);
  expect("after the close", kind, tell('t'), WASI_ESUCCESS);
  expect("give back", kind, tell('u'), WASI_ESUCCESS);
}

static void closed_meanwhile(enum kind kind) {
  int fd = open_file();
  expect("the other takes it", kind, tell('t'), WASI_ESUCCESS);
  struct helper h;
  pthread_t thread;
  helped(&h, &thread, fd);
  int got = take(fd, kind, 1);
  pthread_join(thread, NULL);
  expect("a wait on an fd that was closed", kind, got, kind == FLOCK ? WASI_ESUCCESS : WASI_EBADF);
  expect("nothing stays behind", kind, tell('t'), WASI_ESUCCESS);
  expect("give back", kind, tell('u'), WASI_ESUCCESS);
}

struct wait {
  int fd;
  enum kind kind;
};

static void* wait_for_it(void* arg) {
  struct wait* w = arg;
  take(w->fd, w->kind, 1);
  return NULL;
}

// A process ends while one of its threads waits, about when the lock comes free.
static void ended_meanwhile(enum kind kind, int round) {
  expect("the other takes it", kind, tell('t'), WASI_ESUCCESS);
  pid_t pid = fork();
  if (pid < 0) {
    fail("fork", kind, pid);
  }
  if (pid == 0) {
    struct wait w = {open_file(), kind};
    pthread_t thread;
    if (pthread_create(&thread, NULL, wait_for_it, &w) != 0) {
      _exit(1);
    }
    nap_ms(20 + round % 5);
    _exit(0);
  }
  nap_ms(20 + round / 5);
  expect("give back", kind, tell('u'), WASI_ESUCCESS);
  int status = -1;
  expect("waitpid", kind, waitpid(pid, &status, 0), pid);
  expect("its status", kind, status, 0);
  // A thread that was about to get the lock may still be on its way out.
  int got = WASI_EAGAIN;
  for (int i = 0; i < 100 && got == WASI_EAGAIN; i++) {
    got = tell('t');
    if (got == WASI_EAGAIN) {
      nap_ms(10);
    }
  }
  expect("nothing stays behind an ended process", kind, got, WASI_ESUCCESS);
  expect("give back", kind, tell('u'), WASI_ESUCCESS);
}

int main(void) {
  for (enum kind kind = FLOCK; kind <= RANGE; kind++) {
    if (pipe(orders) != 0 || pipe(answers) != 0) {
      fail("pipe", kind, -1);
    }
    pid_t other = fork();
    if (other < 0) {
      fail("fork", kind, other);
    }
    if (other == 0) {
      holder(kind);
    }
    for (int round = 0; round < 25; round++) {
      ended_meanwhile(kind, round);
    }
    signals(kind);
    closed_meanwhile(kind);
    char quit = 'q';
    write(orders[1], &quit, 1);
    waitpid(other, NULL, 0);
    for (int i = 0; i < 2; i++) {
      close(orders[i]);
      close(answers[i]);
    }
  }
  printf("waits ok\n");
  return 0;
}
