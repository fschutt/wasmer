// A signal the child handles must reach its handler while the child blocks in a call
// (sleep), also for SIGINT, SIGQUIT and SIGABRT: only SIGKILL ends a process whatever it
// registered. The handler exits with 40 + signal, so the parent sees a normal exit with
// that code, not a termination by the signal.
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

static void on_signal(int sig) { _exit(40 + sig); }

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
  if (fails) return 1;
  printf("kill-handled-signal ok\n");
  return 0;
}
