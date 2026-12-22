// After a guest signal handler ran, a blocking call follows Linux by what the libc
// reported through proc_sigaction (called directly here, so any libc works):
// - a handler without SA_RESTART: read on a pipe, waitpid and poll end with EINTR;
// - with SA_RESTART: read and waitpid go on and complete, poll still ends with EINTR;
// - a signal reported without a handler (SIG_IGN, SIG_DFL) interrupts nothing, even
//   though this libc's callback still runs the function it has on file.
// The parent sends the signal every 50 ms: one that lands before the call starts is
// handled at its entry and does not interrupt it (Linux has the same window).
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

__attribute__((import_module("wasix_32v1"), import_name("proc_sigaction"))) int
wx_sigaction(int sig, unsigned flags);

#define SIGACTION_HANDLER 1u
#define SIGACTION_RESTART 2u

extern char **environ;

static volatile sig_atomic_t flagged;
static void set_flag(int sig) { flagged = sig; }

static void nap_ms(long ms) {
  struct timespec ts = {ms / 1000, (ms % 1000) * 1000 * 1000};
  nanosleep(&ts, NULL);
}

// The child: `how` blocks (poll or read on stdin, waitpid on a grandchild that ends
// after 400 ms); `mode` is plain, restart or nohandler. Exits 0 when the call ended
// as Linux has it, 5 on an unexpected result, 6 on an EINTR that should not be.
static int child(int sig, const char *how, const char *mode) {
  int plain = !strcmp(mode, "plain"), restart = !strcmp(mode, "restart");
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = set_flag;
  sa.sa_flags = restart ? SA_RESTART : 0;
  sigemptyset(&sa.sa_mask);
  if (sigaction(sig, &sa, NULL) != 0) return 2;
  unsigned flags = plain ? SIGACTION_HANDLER : restart ? SIGACTION_HANDLER | SIGACTION_RESTART : 0;
  if (wx_sigaction(sig, flags) != 0) return 3;

  pid_t grandchild = -1;
  if (!strcmp(how, "waitpid")) {
    char *argv[] = {"main.wasm", "nap", NULL};
    if (posix_spawn(&grandchild, "./main-not-asyncified.wasm", NULL, NULL, argv, environ) != 0)
      return 4;
  }
  if (write(1, "r", 1) != 1) return 3;

  // The call is interrupted when the handler has no SA_RESTART; poll always is.
  int want_eintr = plain || (restart && !strcmp(how, "poll"));
  for (;;) {
    int r, st;
    char c;
    if (!strcmp(how, "poll")) {
      struct pollfd pfd = {0, POLLIN, 0};
      r = poll(&pfd, 1, -1);
    } else if (!strcmp(how, "read")) {
      r = (int)read(0, &c, 1);
    } else {
      r = (int)waitpid(grandchild, &st, 0);
    }
    if (r == -1 && errno == EINTR) {
      if (!want_eintr) return 6;
      if (flagged != sig) continue; // a signal handled at the call's entry
      return 0;
    }
    if (want_eintr) return 5;
    // A completed call: data on stdin, or the grandchild reaped. The handler ran on the
    // way (the parent signalled for 300 ms first), except where no handler is on file.
    if (!strcmp(how, "waitpid") ? r != grandchild : r != 1) return 5;
    return restart && flagged != sig ? 7 : 0;
  }
}

static int run(int sig, const char *how, const char *mode) {
  int out[2], in[2];
  if (pipe(out) != 0 || pipe(in) != 0) {
    printf("pipe failed\n");
    return 1;
  }
  posix_spawn_file_actions_t fa;
  posix_spawn_file_actions_init(&fa);
  posix_spawn_file_actions_adddup2(&fa, out[1], 1);
  posix_spawn_file_actions_adddup2(&fa, in[0], 0);
  posix_spawn_file_actions_addclose(&fa, out[0]);
  posix_spawn_file_actions_addclose(&fa, in[1]);
  char signo[8];
  snprintf(signo, sizeof signo, "%d", sig);
  char *argv[] = {"main.wasm", "child", signo, (char *)how, (char *)mode, NULL};
  pid_t pid;
  if (posix_spawn(&pid, "./main-not-asyncified.wasm", &fa, NULL, argv, environ) != 0) {
    printf("spawn failed\n");
    return 1;
  }
  posix_spawn_file_actions_destroy(&fa);
  close(out[1]);
  close(in[0]);
  char ready;
  if (read(out[0], &ready, 1) != 1) {
    printf("%s %s: the child never got ready\n", how, mode);
    return 1;
  }
  close(out[0]);

  int st = 0;
  for (int tries = 0; tries < 100; tries++) {
    kill(pid, sig);
    nap_ms(50);
    // a child that is ready before has no reader any more: its status tells
    if (tries == 6) (void)!write(in[1], "x", 1);
    if (waitpid(pid, &st, WNOHANG) == pid) {
      close(in[1]);
      if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
        printf("%s %s: want exited(0), got status 0x%x (code %d)\n", how, mode, st,
               WIFEXITED(st) ? WEXITSTATUS(st) : -1);
        return 1;
      }
      return 0;
    }
  }
  printf("%s %s: the call never ended\n", how, mode);
  kill(pid, SIGKILL);
  waitpid(pid, &st, 0);
  close(in[1]);
  return 1;
}

int main(int argc, char **argv) {
  if (argc >= 2 && !strcmp(argv[1], "nap")) {
    nap_ms(400);
    return 0;
  }
  if (argc >= 5 && !strcmp(argv[1], "child")) return child(atoi(argv[2]), argv[3], argv[4]);

  signal(SIGPIPE, SIG_IGN);
  // Out of range flags and a handler for SIGKILL are refused.
  int fails = 0;
  if (wx_sigaction(SIGUSR1, 4) != 28 /* EINVAL */) {
    printf("proc_sigaction with an unknown flag did not give EINVAL\n");
    fails++;
  }
  if (wx_sigaction(SIGKILL, SIGACTION_HANDLER) != 28) {
    printf("proc_sigaction with a SIGKILL handler did not give EINVAL\n");
    fails++;
  }

  const char *cases[][2] = {
      {"read", "plain"},    {"waitpid", "plain"},   {"poll", "plain"},
      {"read", "restart"},  {"waitpid", "restart"}, {"poll", "restart"},
      {"poll", "nohandler"},
  };
  for (unsigned i = 0; i < sizeof cases / sizeof cases[0]; i++)
    fails += run(SIGUSR1, cases[i][0], cases[i][1]);
  if (fails) return 1;
  printf("sigaction-restart ok\n");
  return 0;
}
