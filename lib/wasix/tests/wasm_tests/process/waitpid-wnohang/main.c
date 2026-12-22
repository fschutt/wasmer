//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: wnohang: 0 at once while two children run
//#ExpectedStdout: wnohang: reaps the child that exited
//#ExpectedStdout: wnohang: 0 again for the child that runs
//#ExpectedStdout: wnohang: ECHILD without children

// waitpid(-1, &status, WNOHANG) must not wait: with live children and none
// to reap it returns 0 at once (a postmaster calls it in its SIGCHLD path).

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static long ms_now(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return t.tv_sec * 1000L + t.tv_nsec / 1000000L;
}

// A child that exits with `code` once a byte arrives on its pipe.
static pid_t child(int* tell, int code) {
  int fds[2];
  if (pipe(fds) != 0) exit(2);
  pid_t pid = fork();
  if (pid == 0) {
    close(fds[1]);
    char c;
    if (read(fds[0], &c, 1) != 1) _exit(99);
    _exit(code);
  }
  close(fds[0]);
  *tell = fds[1];
  return pid;
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);
  int ta, tb, st = 0;
  pid_t a = child(&ta, 5);
  pid_t b = child(&tb, 7);

  long t0 = ms_now();
  pid_t r = waitpid(-1, &st, WNOHANG);
  long took = ms_now() - t0;
  printf("%swnohang: 0 at once while two children run\n", r == 0 && took < 1000 ? "" : "FAILED ");

  write(tb, "x", 1);
  r = 0;
  for (int i = 0; i < 500 && r == 0; i++) {
    r = waitpid(-1, &st, WNOHANG);
    if (r == 0) usleep(10000);
  }
  printf("%swnohang: reaps the child that exited\n",
         r == b && WIFEXITED(st) && WEXITSTATUS(st) == 7 ? "" : "FAILED ");

  r = waitpid(-1, &st, WNOHANG);
  printf("%swnohang: 0 again for the child that runs\n", r == 0 ? "" : "FAILED ");

  write(ta, "x", 1);
  pid_t ra = waitpid(a, &st, 0);
  errno = 0;
  r = waitpid(-1, &st, WNOHANG);
  printf("%swnohang: ECHILD without children\n",
         ra == a && r == -1 && errno == ECHILD ? "" : "FAILED ");
  return 0;
}
