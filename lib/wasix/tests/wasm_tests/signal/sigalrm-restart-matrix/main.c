//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: restart matrix ok

// Which calls a handled signal interrupts, as on Linux (signal(7)). A 20 ms
// interval timer delivers SIGALRM to a handler while the process blocks.
// Each case runs twice: with a handler installed without SA_RESTART, and with
// SA_RESTART.
//   G1 restart always: getaddrinfo (userspace in Linux), posix_spawn.
//   G2 EINTR after a handler, even with SA_RESTART: nanosleep, poll.
//   G3 EINTR without SA_RESTART, restarted with it: waitpid, read on a pipe,
//      accept.
// A call that must restart gets the event it waits for 200 ms later, from a
// forked helper; a call that must fail with EINTR gets it only after 3 s, so
// an engine that wrongly restarts still ends the case. Each case prints one
// line on stderr (the harness compares stdout exactly); any wrong result ends
// the program with exit 1.
//
// Expected to fail for now (L-WASIX-SARESTART): the plain half of G3. The
// engine learns sa_flags from proc_sigaction (wasix-vm/abi/sigaction-abi.txt),
// which only the engine-gated libc line calls; a signal the libc never
// reported counts as HANDLER|RESTART. With a libc that does not report, the
// G3 calls restart where they must return EINTR. Until the libc line that
// calls proc_sigaction is in the harness, these three cases print XFAIL when
// wrong and XPASS when right, and neither counts. Set XFAIL_G3_PLAIN to 0
// then. (The engine fixture signal/sigaction-restart calls proc_sigaction
// itself and tests both halves with any libc.)
#define XFAIL_G3_PLAIN 1

// Also expected to fail for now: G2 nanosleep. The libc's clock_nanosleep
// turns every error of its poll_oneoff into ENOTSUP, so no sleep through the
// libc returns EINTR. That is a libc bug; the engine half is tested by the G2
// poll case, which reaches the same poll_oneoff clock wait. Set
// XFAIL_NANOSLEEP to 0 when the libc in the harness returns EINTR. The helpers
// below sleep with poll for the same reason.
#define XFAIL_NANOSLEEP 1

#include <arpa/inet.h>
#include <errno.h>
#include <netdb.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t alarms;
static int failures;

static void on_alarm(int sig) {
  (void)sig;
  alarms++;
}

static void handler(int restart) {
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = on_alarm;
  sa.sa_flags = restart ? SA_RESTART : 0;
  sigaction(SIGALRM, &sa, NULL);
}

static void timer(int on) {
  struct itimerval it;
  memset(&it, 0, sizeof it);
  if (on) {
    it.it_interval.tv_usec = 20000;
    it.it_value.tv_usec = 20000;
  }
  setitimer(ITIMER_REAL, &it, NULL);
}

static double now(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec + t.tv_nsec / 1e9;
}

// Sleeps ms milliseconds whatever signals arrive, with poll: a nanosleep
// that a signal interrupts fails with ENOTSUP in this libc and gives no
// remaining time.
static void sleep_ms(int ms) {
  double end = now() + ms / 1000.0;
  for (;;) {
    int left = (int)((end - now()) * 1000.0 + 0.5);
    if (left <= 0) {
      return;
    }
    poll(NULL, 0, left);
  }
}

static void report(const char *group, const char *name, int restart, int ok,
                   const char *what) {
  int xfail = (XFAIL_G3_PLAIN && !restart && strcmp(group, "G3") == 0) ||
              (XFAIL_NANOSLEEP && strcmp(name, "nanosleep") == 0);
  const char *verdict = xfail ? (ok ? "XPASS" : "XFAIL") : (ok ? "ok" : "WRONG");
  fprintf(stderr, "%s %s %s: %s %s\n", group, name,
          restart ? "SA_RESTART" : "plain", verdict, what);
  if (!ok && !xfail) {
    failures++;
  }
}

// A forked helper that waits ms milliseconds, then runs fn(arg) and exits.
static pid_t later(int ms, void (*fn)(int), int arg) {
  pid_t p = fork();
  if (p == 0) {
    sleep_ms(ms);
    if (fn) {
      fn(arg);
    }
    _exit(7);
  }
  return p;
}

static void reap(pid_t p) {
  int st;
  timer(0);
  while (waitpid(p, &st, 0) < 0 && errno == EINTR) {
  }
}

static void write_byte(int fd) {
  char c = 'x';
  write(fd, &c, 1);
}

static void connect_to(int port) {
  int s = socket(AF_INET, SOCK_STREAM, 0);
  struct sockaddr_in a;
  memset(&a, 0, sizeof a);
  a.sin_family = AF_INET;
  a.sin_port = htons(port);
  a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
  connect(s, (struct sockaddr *)&a, sizeof a);
  sleep_ms(300);
  close(s);
}

static void g1(int restart) {
  handler(restart);
  timer(1);
  int ok = 1;
  for (int i = 0; i < 5 && ok; i++) {
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof hints);
    hints.ai_socktype = SOCK_STREAM;
    int e = getaddrinfo("localhost", "80", &hints, &res);
    ok = e == 0 && res;
    if (res) {
      freeaddrinfo(res);
    }
  }
  report("G1", "getaddrinfo", restart, ok, "5 lookups under the timer");
  ok = 1;
  for (int i = 0; i < 5 && ok; i++) {
    pid_t pid;
    char *argv[] = {"main", "child", NULL};
    int e = posix_spawn(&pid, "./main", NULL, NULL, argv, NULL);
    int st = 0;
    pid_t r;
    if (e == 0) {
      while ((r = waitpid(pid, &st, 0)) < 0 && errno == EINTR) {
      }
    }
    ok = e == 0 && WIFEXITED(st) && WEXITSTATUS(st) == 9;
  }
  report("G1", "posix_spawn", restart, ok, "5 spawns under the timer");
  timer(0);
}

static void g2(int restart) {
  handler(restart);
  timer(1);
  double t0 = now();
  struct timespec d = {3, 0};
  int r = nanosleep(&d, NULL);
  int e = errno;
  double dt = now() - t0;
  char got[64];
  snprintf(got, sizeof got, "%s after %.2f s",
           r == 0 ? "returned 0" : strerror(e), dt);
  report("G2", "nanosleep", restart, r == -1 && e == EINTR && dt < 2.0, got);
  t0 = now();
  r = poll(NULL, 0, 3000);
  e = errno;
  dt = now() - t0;
  snprintf(got, sizeof got, "%s after %.2f s",
           r == 0 ? "returned 0" : strerror(e), dt);
  report("G2", "poll", restart, r == -1 && e == EINTR && dt < 2.0, got);
  timer(0);
}

static void g3(int restart) {
  handler(restart);
  const char *want = restart ? "restarted" : "EINTR";

  // waitpid: the child exits 200 ms later (restart) or after 3 s (plain)
  pid_t c = later(restart ? 200 : 3000, NULL, 0);
  timer(1);
  int st = 0;
  pid_t r = waitpid(c, &st, 0);
  int e = errno;
  timer(0);
  int ok = restart ? (r == c && WIFEXITED(st) && WEXITSTATUS(st) == 7)
                   : (r == -1 && e == EINTR);
  report("G3", "waitpid", restart, ok, want);
  if (r != c) {
    kill(c, SIGKILL);
    reap(c);
  }

  // read on a pipe: a byte arrives 200 ms later (restart) or after 3 s (plain)
  int p[2];
  pipe(p);
  c = later(restart ? 200 : 3000, write_byte, p[1]);
  timer(1);
  char b;
  ssize_t n = read(p[0], &b, 1);
  e = errno;
  timer(0);
  ok = restart ? (n == 1) : (n == -1 && e == EINTR);
  report("G3", "read pipe", restart, ok, want);
  reap(c);
  close(p[0]);
  close(p[1]);

  // accept: a client connects 200 ms later (restart) or after 3 s (plain)
  int s = socket(AF_INET, SOCK_STREAM, 0);
  struct sockaddr_in a;
  socklen_t al = sizeof a;
  memset(&a, 0, sizeof a);
  a.sin_family = AF_INET;
  a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
  if (s < 0 || bind(s, (struct sockaddr *)&a, sizeof a) != 0 ||
      listen(s, 1) != 0 || getsockname(s, (struct sockaddr *)&a, &al) != 0) {
    report("G3", "accept", restart, 0, "socket setup failed");
    return;
  }
  c = later(restart ? 200 : 3000, connect_to, ntohs(a.sin_port));
  timer(1);
  int x = accept(s, NULL, NULL);
  e = errno;
  timer(0);
  ok = restart ? (x >= 0) : (x == -1 && e == EINTR);
  report("G3", "accept", restart, ok, want);
  if (x >= 0) {
    close(x);
  }
  reap(c);
  close(s);
}

int main(int argc, char **argv) {
  if (argc > 1 && strcmp(argv[1], "child") == 0) {
    return 9;
  }
  for (int restart = 0; restart < 2; restart++) {
    g1(restart);
    g2(restart);
    g3(restart);
  }
  fprintf(stderr, "alarms handled: %d\n", (int)alarms);
  if (failures) {
    printf("%d wrong\n", failures);
    return 1;
  }
  printf("restart matrix ok\n");
  return 0;
}
