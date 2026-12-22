// A signal the child handles must reach its handler while the child blocks in a call
// (sleep), also for SIGINT, SIGQUIT and SIGABRT: only SIGKILL ends a process whatever it
// registered. The handler exits with 40 + signal, so the parent sees a normal exit with
// that code, not a termination by the signal.
//
// A handler that only sets a flag and returns must end a blocking poll(-1) or a sleep
// with EINTR, as on Linux, also with SA_RESTART; the call must not go on waiting. The
// parent sends the signal again every 50 ms, since one that lands before the call starts
// is handled at its entry and does not interrupt it (Linux has the same window).
// waitpid, read and accept follow SA_RESTART: signal/sigaction-restart.
//
// The sleep calls poll_oneoff with one clock subscription, as nanosleep does, but
// directly: clock_nanosleep in wasix-libc up to v2026-10-02.1 turns every poll_oneoff
// error into ENOTSUP, so through the libc no sleep could end with EINTR.
#include <errno.h>
#include <poll.h>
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

static void on_signal(int sig) { _exit(40 + sig); }

static volatile sig_atomic_t flagged;
static void set_flag(int sig) { flagged = sig; }

// The child of the "flag" mode: blocks in `how` until a handled signal interrupts it.
// Exits 0 when the call failed with EINTR after the handler ran.
static int flag_child(int sig, const char *how) {
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = set_flag;
  sigemptyset(&sa.sa_mask);
  if (sigaction(sig, &sa, NULL) != 0) return 2;
  // poll waits on a pipe that never gets data.
  int quiet[2];
  if (pipe(quiet) != 0) return 9;
  struct pollfd pfd = {quiet[0], POLLIN, 0};
  if (write(1, "r", 1) != 1) return 3;
  for (;;) {
    int r;
    if (!strcmp(how, "poll")) {
      r = poll(&pfd, 1, -1);
    } else {
      r = clock_sleep(1000ull * 1000 * 1000 * 1000);
    }
    if (r == -1 && errno == EINTR && flagged == sig) break;
    if (r != -1 || errno != EINTR) return 5;
  }
  return 0;
}

static int run_flag_child(int sig, const char *how) {
  int fds[2];
  if (pipe(fds) != 0) {
    printf("pipe failed\n");
    return 1;
  }
  posix_spawn_file_actions_t fa;
  posix_spawn_file_actions_init(&fa);
  posix_spawn_file_actions_adddup2(&fa, fds[1], 1);
  posix_spawn_file_actions_addclose(&fa, fds[0]);
  char signo[8];
  snprintf(signo, sizeof signo, "%d", sig);
  char *argv[] = {"main.wasm", "flag", signo, (char *)how, NULL};
  pid_t pid;
  if (posix_spawn(&pid, "./main-not-asyncified.wasm", &fa, NULL, argv, environ) != 0) {
    printf("spawn failed\n");
    return 1;
  }
  posix_spawn_file_actions_destroy(&fa);
  close(fds[1]);
  char ready;
  if (read(fds[0], &ready, 1) != 1) {
    printf("flag child %d %s never got ready\n", sig, how);
    return 1;
  }
  close(fds[0]);

  int st = 0;
  for (int tries = 0; tries < 100; tries++) {
    kill(pid, sig);
    struct timespec ts = {0, 50 * 1000 * 1000};
    nanosleep(&ts, NULL);
    pid_t got = waitpid(pid, &st, WNOHANG);
    if (got == pid) {
      if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        printf("%s with a flag handler for %d: want exited(0), got status 0x%x\n", how, sig, st);
        return 1;
      }
      return 0;
    }
  }
  printf("%s with a flag handler for %d: the call never returned EINTR\n", how, sig);
  kill(pid, SIGKILL);
  waitpid(pid, &st, 0);
  return 1;
}

static int run_child(int sig) {
  int fds[2];
  if (pipe(fds) != 0) {
    printf("pipe failed\n");
    return 1;
  }
  posix_spawn_file_actions_t fa;
  posix_spawn_file_actions_init(&fa);
  posix_spawn_file_actions_adddup2(&fa, fds[1], 1);
  posix_spawn_file_actions_addclose(&fa, fds[0]);
  char signo[8];
  snprintf(signo, sizeof signo, "%d", sig);
  char *argv[] = {"main.wasm", "child", signo, NULL};
  pid_t pid;
  if (posix_spawn(&pid, "./main-not-asyncified.wasm", &fa, NULL, argv, environ) != 0) {
    printf("spawn failed\n");
    return 1;
  }
  posix_spawn_file_actions_destroy(&fa);
  close(fds[1]);

  // The child writes one byte once its handler is in place.
  char ready;
  if (read(fds[0], &ready, 1) != 1) {
    printf("child %d never got ready\n", sig);
    return 1;
  }
  close(fds[0]);
  if (kill(pid, sig) != 0) {
    printf("kill(%d) failed\n", sig);
    return 1;
  }
  int st = 0;
  if (waitpid(pid, &st, 0) != pid) {
    printf("waitpid failed\n");
    return 1;
  }
  if (!WIFEXITED(st) || WEXITSTATUS(st) != 40 + sig) {
    printf("kill(%d): want exited(%d) from the handler, got status 0x%x (signaled=%d sig=%d)\n",
           sig, 40 + sig, st, WIFSIGNALED(st), WIFSIGNALED(st) ? WTERMSIG(st) : -1);
    return 1;
  }
  return 0;
}

int main(int argc, char **argv) {
  if (argc >= 4 && !strcmp(argv[1], "flag")) return flag_child(atoi(argv[2]), argv[3]);
  if (argc >= 3 && !strcmp(argv[1], "child")) {
    int sig = atoi(argv[2]);
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_signal;
    sigemptyset(&sa.sa_mask);
    if (sigaction(sig, &sa, NULL) != 0) return 2;
    if (write(1, "r", 1) != 1) return 3;
    for (;;) sleep(1);
  }

  int fails = 0;
  const int sigs[] = {SIGINT, SIGQUIT, SIGABRT, SIGTERM};
  for (unsigned i = 0; i < sizeof sigs / sizeof sigs[0]; i++) fails += run_child(sigs[i]);
  const char *hows[] = {"poll", "sleep"};
  for (unsigned i = 0; i < sizeof hows / sizeof hows[0]; i++) {
    fails += run_flag_child(SIGINT, hows[i]);
    fails += run_flag_child(SIGTERM, hows[i]);
  }
  if (fails) return 1;
  printf("kill-handled-signal ok\n");
  return 0;
}
