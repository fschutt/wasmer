#include <stdio.h>
#include <wasi/api_wasix.h>

static int forks;

// Forks inside the library. `after` is a function of the main module and
// runs in both processes.
int needed_fork(int salt, int (*after)(int pid, int salt)) {
  volatile int kept = salt * 3;
  fflush(stdout);
  __wasi_pid_t pid = -1;
  if (__wasi_proc_fork(__WASI_BOOL_TRUE, &pid) != 0) {
    return -1;
  }
  forks += 1;
  return after((int)pid, kept / 3) + kept;
}

int needed_forks(void) {
  return forks;
}
