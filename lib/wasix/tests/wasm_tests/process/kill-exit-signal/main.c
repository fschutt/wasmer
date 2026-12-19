// A child that a signal ends must reach the parent's waitpid as WIFSIGNALED with that
// signal (Linux semantics), not as a normal exit with code 27 (EINTR).
//
// - SIGKILL never reaches the guest: the engine ends the child by the signal.
// - Every other default action runs in the libc, which registers its signal callback
//   at startup and ends the process with proc_exit_signal(sig). The children here call
//   proc_exit_signal directly, so the engine half is tested with any libc.
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

__attribute__((import_module("wasix_32v1"), import_name("proc_exit_signal"))) int
__wasix_proc_exit_signal(int sig);

extern char **environ;

static int spawn_child(const char *mode, const char *arg, pid_t *pid) {
  char *argv[] = {"main.wasm", (char *)mode, (char *)arg, NULL};
  return posix_spawn(pid, "./main-not-asyncified.wasm", NULL, NULL, argv, environ);
}

static int expect_signaled(const char *what, pid_t pid, int sig) {
  int st = 0;
  if (waitpid(pid, &st, 0) != pid) {
    printf("%s: waitpid failed\n", what);
    return 1;
  }
  if (!WIFSIGNALED(st) || WTERMSIG(st) != sig) {
    printf("%s: want signaled(%d), got status 0x%x (exited=%d code=%d)\n", what, sig, st,
           WIFEXITED(st), WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    return 1;
  }
  return 0;
}

int main(int argc, char **argv) {
  if (argc >= 2 && !strcmp(argv[1], "sleep")) {
    for (;;) sleep(1);
  }
  if (argc >= 3 && !strcmp(argv[1], "exit-signal")) {
    __wasix_proc_exit_signal(atoi(argv[2]));
    return 3; // not reached
  }
  if (argc >= 2 && !strcmp(argv[1], "invalid")) {
    // Signal 0 is no signal: the call fails with EINVAL and the process goes on.
    return __wasix_proc_exit_signal(0) == 28 /* EINVAL */ ? 4 : 5;
  }

  int fails = 0;
  pid_t pid;

  if (spawn_child("sleep", NULL, &pid) != 0) {
    printf("spawn failed\n");
    return 1;
  }
  struct timespec ts = {0, 100 * 1000 * 1000};
  nanosleep(&ts, NULL);
  if (kill(pid, SIGKILL) != 0) {
    printf("kill(SIGKILL) failed\n");
    return 1;
  }
  fails += expect_signaled("kill(SIGKILL)", pid, SIGKILL);

  const int sigs[] = {SIGTERM, SIGINT, SIGUSR1, SIGHUP, SIGABRT, SIGQUIT, SIGPIPE};
  for (unsigned i = 0; i < sizeof sigs / sizeof sigs[0]; i++) {
    char arg[8];
    snprintf(arg, sizeof arg, "%d", sigs[i]);
    if (spawn_child("exit-signal", arg, &pid) != 0) {
      printf("spawn failed\n");
      return 1;
    }
    char what[40];
    snprintf(what, sizeof what, "proc_exit_signal(%d)", sigs[i]);
    fails += expect_signaled(what, pid, sigs[i]);
  }

  if (spawn_child("invalid", NULL, &pid) != 0) {
    printf("spawn failed\n");
    return 1;
  }
  int st = 0;
  waitpid(pid, &st, 0);
  if (!WIFEXITED(st) || WEXITSTATUS(st) != 4) {
    printf("proc_exit_signal(0): want exited(4), got status 0x%x\n", st);
    fails++;
  }

  if (fails) return 1;
  printf("kill-exit-signal ok\n");
  return 0;
}
