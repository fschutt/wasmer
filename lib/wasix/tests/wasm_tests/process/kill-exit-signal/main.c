// A child that a signal ends must reach the parent's waitpid as WIFSIGNALED with that
// signal (Linux semantics), not as a normal exit with code 27 (EINTR). The child installs
// no handler, so the engine applies the POSIX default action; SIGTERM and SIGUSR1 end the
// process too. raise() on itself must give the same status.
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

extern char **environ;

static int spawn_child(const char *mode, pid_t *pid) {
  char *argv[] = {"main.wasm", (char *)mode, NULL};
  return posix_spawn(pid, "./main-not-asyncified.wasm", NULL, NULL, argv, environ);
}

static int expect_signaled(const char *what, int st, int sig) {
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
  if (argc >= 2 && !strcmp(argv[1], "raise-term")) {
    raise(SIGTERM);
    return 3;
  }

  int fails = 0;
  const int sigs[] = {SIGTERM, SIGINT, SIGKILL, SIGUSR1, SIGHUP};
  for (unsigned i = 0; i < sizeof sigs / sizeof sigs[0]; i++) {
    pid_t pid;
    if (spawn_child("sleep", &pid) != 0) {
      printf("spawn failed\n");
      return 1;
    }
    struct timespec ts = {0, 100 * 1000 * 1000};
    nanosleep(&ts, NULL);
    if (kill(pid, sigs[i]) != 0) {
      printf("kill(%d) failed\n", sigs[i]);
      return 1;
    }
    int st = 0;
    if (waitpid(pid, &st, 0) != pid) {
      printf("waitpid failed\n");
      return 1;
    }
    char what[32];
    snprintf(what, sizeof what, "kill(%d)", sigs[i]);
    fails += expect_signaled(what, st, sigs[i]);
  }

  pid_t pid;
  if (spawn_child("raise-term", &pid) != 0) {
    printf("spawn failed\n");
    return 1;
  }
  int st = 0;
  waitpid(pid, &st, 0);
  fails += expect_signaled("raise(SIGTERM)", st, SIGTERM);

  if (fails) return 1;
  printf("kill-exit-signal ok\n");
  return 0;
}
