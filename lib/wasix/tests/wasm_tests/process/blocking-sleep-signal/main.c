// With the enable_blocking_sleep capability, a poll_oneoff with one clock subscription
// sleeps on the OS thread. A signal must still end that sleep at once, as it ends the
// async wait:
// - SIGKILL ends a child that sleeps for 1000 s within about a second;
// - a handler that only sets a flag ends the sleep with EINTR, also within about a second.
// The children sleep through poll_oneoff directly: clock_nanosleep in wasix-libc up to
// v2026-10-02.1 turns every poll_oneoff error into ENOTSUP.
#include <errno.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <wasi/api.h>

extern char **environ;

// nanosleep as the engine sees it: one relative clock subscription to poll_oneoff.
static int clock_sleep(__wasi_timestamp_t ns) {
  __wasi_subscription_t sub;
  memset(&sub, 0, sizeof sub);
  sub.u.tag = __WASI_EVENTTYPE_CLOCK;
  sub.u.u.clock.id = __WASI_CLOCKID_MONOTONIC;
  sub.u.u.clock.timeout = ns;
  __wasi_event_t ev;
  __wasi_size_t n = 0;
  __wasi_errno_t e = __wasi_poll_oneoff(&sub, &ev, 1, &n);
  if (e != 0) {
    errno = e;
    return -1;
  }
  return 0;
}

static long now_ms(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return ts.tv_sec * 1000L + ts.tv_nsec / 1000000L;
}

static volatile sig_atomic_t flagged;
static void set_flag(int sig) { flagged = sig; }

#define LONG_SLEEP (1000ull * 1000 * 1000 * 1000)

// "sleep": sleeps 1000 s and exits 3 if it ever wakes. "flag": the same with a SIGUSR1
// handler; exits 0 when the sleep ended with EINTR after the handler ran.
static int child(const char *mode) {
  if (!strcmp(mode, "flag")) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = set_flag;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGUSR1, &sa, NULL) != 0) return 2;
  }
  if (write(1, "r", 1) != 1) return 4;
  for (;;) {
    int r = clock_sleep(LONG_SLEEP);
    if (strcmp(mode, "flag")) return 3;
    if (r == -1 && errno == EINTR && flagged == SIGUSR1) return 0;
    if (r != -1 || errno != EINTR) return 5;
  }
}

static int spawn_ready(const char *mode, pid_t *pid) {
  int fds[2];
  if (pipe(fds) != 0) return -1;
  posix_spawn_file_actions_t fa;
  posix_spawn_file_actions_init(&fa);
  posix_spawn_file_actions_adddup2(&fa, fds[1], 1);
  posix_spawn_file_actions_addclose(&fa, fds[0]);
  char *argv[] = {"main.wasm", (char *)mode, NULL};
  int rc = posix_spawn(pid, "./main-not-asyncified.wasm", &fa, NULL, argv, environ);
  posix_spawn_file_actions_destroy(&fa);
  close(fds[1]);
  char ready;
  if (rc != 0 || read(fds[0], &ready, 1) != 1) {
    close(fds[0]);
    return -1;
  }
  close(fds[0]);
  // The child wrote before it slept: give it time to enter the sleep.
  clock_sleep(100ull * 1000 * 1000);
  return 0;
}

// Sends `sig` (again every 20 ms for a handled signal: one that lands before the sleep
// starts is handled at its entry) until the child is reaped, for at most `limit_ms`.
// Gives the time it took, or -1 when the child still ran.
static long reap_within(pid_t pid, int sig, int repeat, long limit_ms, int *st) {
  long start = now_ms();
  kill(pid, sig);
  for (;;) {
    pid_t got = waitpid(pid, st, WNOHANG);
    if (got == pid) return now_ms() - start;
    if (got != 0) return -2;
    if (now_ms() - start > limit_ms) return -1;
    clock_sleep(20ull * 1000 * 1000);
    if (repeat) kill(pid, sig);
  }
}

int main(int argc, char **argv) {
  if (argc >= 2) return child(argv[1]);

  int fails = 0, st = 0;
  pid_t pid;

  if (spawn_ready("sleep", &pid) != 0) {
    printf("spawn failed\n");
    return 1;
  }
  long ms = reap_within(pid, SIGKILL, 0, 1500, &st);
  if (ms < 0) {
    printf("a sleeper killed with SIGKILL still ran after 1500 ms (%ld)\n", ms);
    return 1;  // the child cannot be reaped
  }
  if (!WIFSIGNALED(st) || WTERMSIG(st) != SIGKILL) {
    printf("SIGKILL'd sleeper: want signaled(9), got status 0x%x\n", st);
    fails++;
  }

  if (spawn_ready("flag", &pid) != 0) {
    printf("spawn failed\n");
    return 1;
  }
  ms = reap_within(pid, SIGUSR1, 1, 1500, &st);
  if (ms < 0) {
    printf("a flag handler did not end the blocking sleep within 1500 ms (%ld)\n", ms);
    kill(pid, SIGKILL);
    waitpid(pid, &st, 0);
    return 1;
  }
  if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
    printf("flag handler: want exited(0) after EINTR, got status 0x%x\n", st);
    fails++;
  }

  if (fails) return 1;
  printf("blocking-sleep-signal ok\n");
  return 0;
}
