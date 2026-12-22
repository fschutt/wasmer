//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: a full pipe behaves as on Linux
// A pipe holds 64 KiB. A write waits until a reader has made room, and poll and
// epoll tell when it has; a write of at most PIPE_BUF bytes is never split. What
// ends a write that waits: the last reader goes (SIGPIPE, EPIPE), a signal with a
// handler (EINTR or a part of the count) and SIGKILL. The same program passes on
// Linux: cc main.c && ./a.out
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum { CAPACITY = 65536, ATOMIC = 4096 };

#ifdef __wasm__
// What a newer libc tells the engine in sigaction itself
__attribute__((import_module("wasix_32v1"), import_name("proc_sigaction"))) int
wx_sigaction(int sig, unsigned flags);
#endif

#define CHECK(what)                                                     \
  do {                                                                  \
    if (!(what)) {                                                      \
      printf("line %d: %s (errno %d)\n", __LINE__, #what, errno);       \
      fflush(stdout);                                                   \
      _exit(1);                                                         \
    }                                                                   \
  } while (0)

static char big[4 * CAPACITY];

static void nap_ms(long ms) {
  struct timespec ts = {ms / 1000, (ms % 1000) * 1000 * 1000};
  while (nanosleep(&ts, &ts) != 0 && errno == EINTR) {
  }
}

static double now(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return ts.tv_sec + ts.tv_nsec / 1e9;
}

static void set_nonblocking(int fd, int on) {
  int flags = fcntl(fd, F_GETFL);
  CHECK(flags >= 0);
  CHECK(fcntl(fd, F_SETFL, on ? flags | O_NONBLOCK : flags & ~O_NONBLOCK) == 0);
}

static int writable(int fd, int timeout) {
  struct pollfd pfd = {fd, POLLOUT, 0};
  int n = poll(&pfd, 1, timeout);
  CHECK(n >= 0);
  return n == 1 && (pfd.revents & POLLOUT) != 0;
}

static void read_exactly(int fd, size_t count) {
  while (count > 0) {
    ssize_t got = read(fd, big, count < sizeof big ? count : sizeof big);
    CHECK(got > 0);
    count -= got;
  }
}

// The status of a child that has to end within 10 seconds
static int status_of(pid_t pid) {
  int status;
  for (double end = now() + 10; now() < end; nap_ms(10)) {
    pid_t got = waitpid(pid, &status, WNOHANG);
    CHECK(got >= 0);
    if (got == pid) return status;
  }
  printf("a child did not end\n");
  kill(pid, SIGKILL);
  _exit(1);
}

static int exited_well(pid_t pid) {
  int status = status_of(pid);
  return WIFEXITED(status) && WEXITSTATUS(status) == 0;
}

static void without_waiting(void) {
  int fds[2];
  CHECK(pipe(fds) == 0);
  set_nonblocking(fds[1], 1);
  CHECK(writable(fds[1], 0));
  CHECK(write(fds[1], big, sizeof big) == CAPACITY);
  CHECK(!writable(fds[1], 0));
  CHECK(write(fds[1], big, 1) == -1 && errno == EAGAIN);
  // Some bytes of room are not enough for a write that must not be split.
  read_exactly(fds[0], 100);
  CHECK(!writable(fds[1], 0));
  CHECK(write(fds[1], big, ATOMIC) == -1 && errno == EAGAIN);
  read_exactly(fds[0], 2 * ATOMIC - 100);
  CHECK(writable(fds[1], 0));
  CHECK(write(fds[1], big, sizeof big) == 2 * ATOMIC);
  CHECK(write(fds[1], big, 0) == 0);
  close(fds[0]);
  close(fds[1]);

  CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, fds) == 0);
  set_nonblocking(fds[1], 1);
  size_t total = 0;
  for (ssize_t n; (n = write(fds[1], big, ATOMIC)) > 0;) {
    total += n;
    CHECK(total < 16 * CAPACITY);
  }
  CHECK(errno == EAGAIN && total >= CAPACITY);
  CHECK(!writable(fds[1], 0));
  CHECK(send(fds[1], big, 1000 * 1000, MSG_DONTWAIT) == -1 && errno == EAGAIN);
  read_exactly(fds[0], total);
  CHECK(writable(fds[1], 0));
  close(fds[0]);
  close(fds[1]);
}

// A child that reads `count` bytes after 100 ms, and ends when the pipe does
static pid_t late_reader(int fds[2], size_t count) {
  pid_t pid = fork();
  CHECK(pid >= 0);
  if (pid == 0) {
    close(fds[1]);
    nap_ms(100);
    read_exactly(fds[0], count);
    while (read(fds[0], big, sizeof big) > 0) {
    }
    _exit(0);
  }
  close(fds[0]);
  return pid;
}

static void poll_wakes(void) {
  int fds[2];
  CHECK(pipe(fds) == 0);
  CHECK(write(fds[1], big, CAPACITY) == CAPACITY);
  CHECK(!writable(fds[1], 0));
  pid_t reader = late_reader(fds, ATOMIC);
  CHECK(writable(fds[1], 5000));
  close(fds[1]);
  CHECK(exited_well(reader));
}

static void epoll_wakes(int edge) {
  int fds[2];
  CHECK(pipe(fds) == 0);
  set_nonblocking(fds[1], 1);
  int ep = epoll_create1(EPOLL_CLOEXEC);
  CHECK(ep >= 0);
  struct epoll_event ev = {.events = EPOLLOUT | (edge ? EPOLLET : 0), .data.fd = fds[1]};
  CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, fds[1], &ev) == 0);
  CHECK(epoll_wait(ep, &ev, 1, 0) == 1 && ev.events == EPOLLOUT);
  CHECK(epoll_wait(ep, &ev, 1, 0) == (edge ? 0 : 1));

  while (write(fds[1], big, sizeof big) > 0) {
  }
  CHECK(errno == EAGAIN);
  CHECK(epoll_wait(ep, &ev, 1, 50) == 0);
  pid_t reader = late_reader(fds, CAPACITY);
  CHECK(epoll_wait(ep, &ev, 1, 5000) == 1 && ev.events == EPOLLOUT);
  CHECK(write(fds[1], big, ATOMIC) == ATOMIC);
  close(fds[1]);
  CHECK(exited_well(reader));

  CHECK(pipe(fds) == 0);
  ev.events = EPOLLOUT | (edge ? EPOLLET : 0);
  ev.data.fd = fds[1];
  CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, fds[1], &ev) == 0);
  CHECK(epoll_wait(ep, &ev, 1, 0) == 1);
  close(fds[0]);
  CHECK(epoll_wait(ep, &ev, 1, 5000) == 1 && (ev.events & EPOLLERR) != 0);
  close(fds[1]);
  close(ep);
}

static void a_long_write_waits_and_loses_nothing(void) {
  int fds[2];
  CHECK(pipe(fds) == 0);
  pid_t writer = fork();
  CHECK(writer >= 0);
  if (writer == 0) {
    close(fds[0]);
    for (size_t i = 0; i < sizeof big; i++) big[i] = i % 251;
    _exit(write(fds[1], big, sizeof big) == sizeof big ? 0 : 1);
  }
  close(fds[1]);
  nap_ms(200);
  int status;
  CHECK(waitpid(writer, &status, WNOHANG) == 0);
  size_t total = 0;
  for (ssize_t got; (got = read(fds[0], big, 5000)) != 0; total += got) {
    CHECK(got > 0);
    for (ssize_t i = 0; i < got; i++) CHECK((unsigned char)big[i] == (total + i) % 251);
  }
  CHECK(total == sizeof big);
  close(fds[0]);
  CHECK(exited_well(writer));
}

struct block {
  uint32_t writer, number, length;
  char fill[ATOMIC - 12];
};

static void blocks_of_many_writers_stay_whole(void) {
  enum { WRITERS = 4, BLOCKS = 150 };
  int fds[2];
  CHECK(pipe(fds) == 0);
  pid_t pids[WRITERS];
  static struct block block;
  for (uint32_t w = 0; w < WRITERS; w++) {
    pids[w] = fork();
    CHECK(pids[w] >= 0);
    if (pids[w] == 0) {
      close(fds[0]);
      memset(block.fill, 'a' + w, sizeof block.fill);
      block.writer = w;
      for (uint32_t i = 0; i < BLOCKS; i++) {
        block.number = i;
        block.length = i % 3 == 0 ? ATOMIC : 12 + (i * 577 + w * 131) % (ATOMIC - 12);
        if (write(fds[1], &block, block.length) != (ssize_t)block.length) _exit(1);
      }
      _exit(0);
    }
  }
  close(fds[1]);

  uint32_t next[WRITERS] = {0};
  for (int blocks = 0; blocks < WRITERS * BLOCKS; blocks++) {
    size_t have = 0, want = 12;
    while (have < want) {
      ssize_t got = read(fds[0], (char *)&block + have, want - have);
      CHECK(got > 0);
      have += got;
      if (have == 12) {
        CHECK(block.writer < WRITERS && block.length >= 12 && block.length <= ATOMIC);
        want = block.length;
      }
    }
    CHECK(block.number == next[block.writer]++);
    for (size_t i = 0; i < want - 12; i++) CHECK(block.fill[i] == (char)('a' + block.writer));
  }
  CHECK(read(fds[0], big, 1) == 0);
  close(fds[0]);
  for (int w = 0; w < WRITERS; w++) CHECK(exited_well(pids[w]));
}

static volatile sig_atomic_t handled;
static void on_signal(int sig) { handled = sig; }

static void handle(int sig, int flags) {
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = on_signal;
  sa.sa_flags = flags;
  CHECK(sigaction(sig, &sa, NULL) == 0);
#ifdef __wasm__
  CHECK(wx_sigaction(sig, flags & SA_RESTART ? 3 : 1) == 0);
#endif
}

// How a child ends a write that waits
enum { TO_THE_END, IGNORES, HANDLES, INTERRUPTED, IN_PART, RESTARTED };

static pid_t waiting_writer(int fds[2], int how) {
  CHECK(pipe(fds) == 0);
  pid_t pid = fork();
  CHECK(pid >= 0);
  if (pid > 0) {
    close(fds[1]);
    nap_ms(200);
    return pid;
  }
  close(fds[0]);
  switch (how) {
    case TO_THE_END:
      (void)!write(fds[1], big, sizeof big);
      _exit(3);
    case IGNORES:
    case HANDLES:
      if (how == IGNORES) signal(SIGPIPE, SIG_IGN);
      else handle(SIGPIPE, 0);
      // what is in the pipe counts, and the next write tells why
      CHECK(write(fds[1], big, sizeof big) == CAPACITY);
      CHECK(how == IGNORES || handled == SIGPIPE);
      CHECK(write(fds[1], big, 1) == -1 && errno == EPIPE);
      _exit(0);
    case INTERRUPTED:
      handle(SIGUSR1, 0);
      CHECK(write(fds[1], big, CAPACITY) == CAPACITY);
      CHECK(write(fds[1], big, 1) == -1 && errno == EINTR && handled == SIGUSR1);
      _exit(0);
    case IN_PART:
      handle(SIGUSR1, SA_RESTART);
      CHECK(write(fds[1], big, sizeof big) == CAPACITY && handled == SIGUSR1);
      _exit(0);
    case RESTARTED:
      handle(SIGUSR1, SA_RESTART);
      CHECK(write(fds[1], big, CAPACITY) == CAPACITY);
      CHECK(write(fds[1], big, CAPACITY) == CAPACITY && handled == SIGUSR1);
      _exit(0);
  }
  _exit(4);
}

static void what_ends_a_write_that_waits(void) {
  int fds[2], status;
  pid_t pid = waiting_writer(fds, TO_THE_END);
  close(fds[0]);
  status = status_of(pid);
  CHECK(WIFSIGNALED(status) && WTERMSIG(status) == SIGPIPE);

  pid = waiting_writer(fds, IGNORES);
  close(fds[0]);
  CHECK(exited_well(pid));
  pid = waiting_writer(fds, HANDLES);
  close(fds[0]);
  CHECK(exited_well(pid));

  pid = waiting_writer(fds, TO_THE_END);
  double start = now();
  CHECK(kill(pid, SIGKILL) == 0);
  status = status_of(pid);
  CHECK(WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL && now() - start < 5);
  close(fds[0]);

  pid = waiting_writer(fds, INTERRUPTED);
  CHECK(kill(pid, SIGUSR1) == 0);
  CHECK(exited_well(pid));
  close(fds[0]);
  pid = waiting_writer(fds, IN_PART);
  CHECK(kill(pid, SIGUSR1) == 0);
  CHECK(exited_well(pid));
  close(fds[0]);

  pid = waiting_writer(fds, RESTARTED);
  CHECK(kill(pid, SIGUSR1) == 0);
  nap_ms(200);
  CHECK(waitpid(pid, &status, WNOHANG) == 0);
  read_exactly(fds[0], 2 * CAPACITY);
  CHECK(exited_well(pid));
  close(fds[0]);
}

int main(void) {
  without_waiting();
  poll_wakes();
  epoll_wakes(0);
  epoll_wakes(1);
  a_long_write_waits_and_loses_nothing();
  blocks_of_many_writers_stay_whole();
  what_ends_a_write_that_waits();
  puts("a full pipe behaves as on Linux");
  return 0;
}
