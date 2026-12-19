// fork() inside a library that the main module is linked against.
//
// The main module calls the library through an import, not through a
// function pointer from dlsym.

#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

int needed_fork(int salt, int (*after)(int pid, int salt));
int needed_forks(void);

static int seen_pid = -2;

static int after_fork(int pid, int salt) {
  seen_pid = pid;
  return salt == 14 ? 100 : -1000;
}

int main(void) {
  int got = needed_fork(14, after_fork);

  if (seen_pid == 0) {
    printf("child: needed_fork = %d, forks %d\n", got, needed_forks());
    return got == 142 && needed_forks() == 1 ? 24 : 1;
  }
  if (seen_pid < 0) {
    printf("needed_fork returned %d without a fork\n", got);
    return 1;
  }

  int status = 0;
  if (waitpid(seen_pid, &status, 0) != seen_pid || !WIFEXITED(status)) {
    printf("no child to wait for\n");
    return 1;
  }
  printf("parent: needed_fork = %d, forks %d, child exited with %d\n", got,
         needed_forks(), WEXITSTATUS(status));
  return got == 142 && needed_forks() == 1 && WEXITSTATUS(status) == 24 ? 0 : 1;
}
