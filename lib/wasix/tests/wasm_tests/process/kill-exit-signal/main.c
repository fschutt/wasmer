// A child that a signal ends must reach the parent's waitpid as WIFSIGNALED with that
// signal (Linux semantics), not as a normal exit with code 27 (EINTR).
//
// - SIGKILL never reaches the guest: the engine ends the child by the signal, also
//   when the child does not block but keeps making calls (the "spin" child).
// - A negative exit code is a normal exit with its low 8 bits, as on Linux:
//   proc_exit(-241) is exited(15), never signaled(SIGTERM), and proc_exit(-1) is 255.
// - waitpid(WNOHANG) on a running child reaps nothing and gives 0, for the pid and for
//   -1; waitpid(-1) finds the child later. Without a child, waitpid(-1, WNOHANG) is ECHILD.
// - Every other default action runs in the libc, which registers its signal callback
//   at startup and ends the process with proc_exit_signal(sig). The children here call
//   proc_exit_signal directly, so the engine half is tested with any libc.
#include <errno.h>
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
__attribute__((import_module("wasi_snapshot_preview1"), import_name("proc_exit"))) _Noreturn void
__wasi_raw_proc_exit(int code);

extern char **environ;

static int spawn_child(const char *mode, const char *arg, pid_t *pid) {
  char *argv[] = {"main.wasm", (char *)mode, (char *)arg, NULL};
  return posix_spawn(pid, "./main-not-asyncified.wasm", NULL, NULL, argv, environ);
}

static int expect_exited(const char *what, pid_t pid, int code) {
  int st = 0;
  if (waitpid(pid, &st, 0) != pid) {
    printf("%s: waitpid failed\n", what);
    return 1;
  }
  if (!WIFEXITED(st) || WEXITSTATUS(st) != code) {
    printf("%s: want exited(%d), got status 0x%x (signaled=%d sig=%d)\n", what, code, st,
           WIFSIGNALED(st), WIFSIGNALED(st) ? WTERMSIG(st) : -1);
    return 1;
  }
  return 0;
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
  if (argc >= 2 && !strcmp(argv[1], "spin")) {
    // Calls that never block: SIGKILL must end the child at the next call's entry.
    if (write(1, "r", 1) != 1) return 3;
    struct timespec ts;
    for (;;) clock_gettime(CLOCK_MONOTONIC, &ts);
  }
  if (argc >= 3 && !strcmp(argv[1], "exit-code")) {
    __wasi_raw_proc_exit(atoi(argv[2]));
  }
  if (argc >= 2 && !strcmp(argv[1], "invalid")) {
    // Signal 0 is no signal, and SIGCHLD, SIGCONT and SIGWINCH do not end a process by
    // default: the call fails with EINVAL and the process goes on.
    if (__wasix_proc_exit_signal(0) != 28 /* EINVAL */) return 5;
    if (__wasix_proc_exit_signal(SIGCHLD) != 28) return 6;
    if (__wasix_proc_exit_signal(SIGCONT) != 28) return 7;
    if (__wasix_proc_exit_signal(SIGWINCH) != 28) return 8;
    return 4;
  }

  int fails = 0;
  pid_t pid;
  int st = 0;

  errno = 0;
  if (waitpid(-1, &st, WNOHANG) != -1 || errno != ECHILD) {
    printf("waitpid(-1, WNOHANG) without a child did not give ECHILD (errno %d)\n", errno);
    fails++;
  }

  if (spawn_child("sleep", NULL, &pid) != 0) {
    printf("spawn failed\n");
    return 1;
  }
  struct timespec ts = {0, 100 * 1000 * 1000};
  nanosleep(&ts, NULL);
  if (waitpid(pid, &st, WNOHANG) != 0) {
    printf("waitpid(WNOHANG) on a running child did not give 0\n");
    fails++;
  }
  if (waitpid(-1, &st, WNOHANG) != 0) {
    printf("waitpid(-1, WNOHANG) with a running child did not give 0\n");
    fails++;
  }
  if (kill(pid, SIGKILL) != 0) {
    printf("kill(SIGKILL) failed\n");
    return 1;
  }
  // WNOHANG reaped nothing, so waiting for any child finds this one.
  st = 0;
  pid_t got = waitpid(-1, &st, 0);
  if (got != pid || !WIFSIGNALED(st) || WTERMSIG(st) != SIGKILL) {
    printf("kill(SIGKILL) after WNOHANG: waitpid(-1) gave %d, status 0x%x\n", (int)got, st);
    fails++;
  }

  {
    int fds[2];
    if (pipe(fds) != 0) {
      printf("pipe failed\n");
      return 1;
    }
    posix_spawn_file_actions_t fa;
    posix_spawn_file_actions_init(&fa);
    posix_spawn_file_actions_adddup2(&fa, fds[1], 1);
    posix_spawn_file_actions_addclose(&fa, fds[0]);
    char *argv[] = {"main.wasm", "spin", NULL};
    if (posix_spawn(&pid, "./main-not-asyncified.wasm", &fa, NULL, argv, environ) != 0) {
      printf("spawn failed\n");
      return 1;
    }
    posix_spawn_file_actions_destroy(&fa);
    close(fds[1]);
    char ready;
    if (read(fds[0], &ready, 1) != 1) {
      printf("spin child never got ready\n");
      return 1;
    }
    close(fds[0]);
    if (kill(pid, SIGKILL) != 0) {
      printf("kill(SIGKILL) failed\n");
      return 1;
    }
    fails += expect_signaled("kill(SIGKILL) of a spinning child", pid, SIGKILL);
  }

  const int codes[] = {-241, -1, -247, 300};
  for (unsigned i = 0; i < sizeof codes / sizeof codes[0]; i++) {
    char arg[16];
    snprintf(arg, sizeof arg, "%d", codes[i]);
    if (spawn_child("exit-code", arg, &pid) != 0) {
      printf("spawn failed\n");
      return 1;
    }
    char what[40];
    snprintf(what, sizeof what, "proc_exit(%d)", codes[i]);
    fails += expect_exited(what, pid, codes[i] & 0xff);
  }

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
  st = 0;
  waitpid(pid, &st, 0);
  if (!WIFEXITED(st) || WEXITSTATUS(st) != 4) {
    printf("proc_exit_signal(0): want exited(4), got status 0x%x\n", st);
    fails++;
  }

  if (fails) return 1;
  printf("kill-exit-signal ok\n");
  return 0;
}
