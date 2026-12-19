#include <stdio.h>
#include <wasi/api_wasix.h>

// Data and thread-local data of the shared module. Both must be the same in
// the child as in the parent at the fork.
static int calls;
static _Thread_local int tls_calls = 7;

int side_add(int a, int b) {
  calls += 1;
  tls_calls += 1;
  return a + b;
}

int side_calls(void) {
  return calls;
}

int side_tls_calls(void) {
  return tls_calls;
}

// Forks inside the shared module. `after` is a function of the main module
// and runs in both processes.
int side_fork(int salt, int (*after)(int pid, int salt)) {
  volatile int kept = salt * 3;
  fflush(stdout);
  __wasi_pid_t pid = -1;
  if (__wasi_proc_fork(__WASI_BOOL_TRUE, &pid) != 0) {
    return -1;
  }
  calls += 1;
  return after((int)pid, kept / 3) + kept;
}
