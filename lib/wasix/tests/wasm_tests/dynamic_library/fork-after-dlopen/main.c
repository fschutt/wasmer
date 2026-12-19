// fork() in a dynamically linked program, after dlopen.
//
// The fork runs inside the shared module, below a frame of the main module.
// Then both processes call into the shared module again, and each one loads
// a library that was not loaded at the fork.

#include <dlfcn.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

static int (*side_add)(int, int);
static int (*side_calls)(void);
static int (*side_tls_calls)(void);
static int (*side_fork)(int, int (*)(int, int));

static int seen_pid = -2;

static int after_fork(int pid, int salt) {
  seen_pid = pid;
  return salt == 14 ? 100 : -1000;
}

// Each process has a linker of its own after the fork, so both can load the
// same library.
static int load_extra(void) {
  void* handle = dlopen("./libextra.so", RTLD_NOW | RTLD_GLOBAL);
  if (!handle) {
    fprintf(stderr, "dlopen of libextra failed: %s\n", dlerror());
    return -1;
  }
  int (*extra_mul)(int, int) = dlsym(handle, "extra_mul");
  if (!extra_mul) {
    fprintf(stderr, "dlsym of extra_mul failed: %s\n", dlerror());
    return -1;
  }
  return extra_mul(6, 7);
}

int main(void) {
  void* handle = dlopen("./libside.so", RTLD_NOW | RTLD_GLOBAL);
  if (!handle) {
    fprintf(stderr, "dlopen failed: %s\n", dlerror());
    return 1;
  }

  side_add = dlsym(handle, "side_add");
  side_calls = dlsym(handle, "side_calls");
  side_tls_calls = dlsym(handle, "side_tls_calls");
  side_fork = dlsym(handle, "side_fork");
  if (!side_add || !side_calls || !side_tls_calls || !side_fork) {
    fprintf(stderr, "dlsym failed: %s\n", dlerror());
    return 1;
  }

  if (side_add(20, 1) != 21) {
    fprintf(stderr, "side_add failed before the fork\n");
    return 1;
  }

  int got = side_fork(14, after_fork);
  if (got != 142) {
    printf("side_fork returned %d\n", got);
    return 1;
  }

  if (seen_pid == 0) {
    // The linker of the child knows the module and its symbols.
    int (*again)(int, int) = dlsym(handle, "side_add");
    if (again != side_add) {
      printf("child: dlsym gives another function pointer\n");
      return 1;
    }
    int sum = again(40, 2);
    int extra = load_extra();
    printf("child: side_add = %d, calls %d, tls calls %d, extra_mul = %d\n", sum,
           side_calls(), side_tls_calls(), extra);
    return sum == 42 && side_calls() == 3 && side_tls_calls() == 9 && extra == 42
               ? 23
               : 1;
  }

  int status = 0;
  if (waitpid(seen_pid, &status, 0) != seen_pid || !WIFEXITED(status)) {
    printf("no child to wait for\n");
    return 1;
  }
  int sum = side_add(1, 2);
  int extra = load_extra();
  printf(
      "parent: side_add = %d, calls %d, tls calls %d, extra_mul = %d, child "
      "exited with %d\n",
      sum, side_calls(), side_tls_calls(), extra, WEXITSTATUS(status));
  return sum == 3 && side_calls() == 3 && side_tls_calls() == 9 &&
                 extra == 42 && WEXITSTATUS(status) == 23
             ? 0
             : 1;
}
