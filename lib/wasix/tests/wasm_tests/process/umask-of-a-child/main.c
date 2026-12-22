//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: ok

// The umask is of the process: a fork copies it, a change in the child is its own, and
// a program that is started keeps it (`umask 077; mkdir d` of a shell). The call is not
// in the libc of these tests, so it is named here.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

__attribute__((import_module("wasix_32v1"), import_name("proc_umask"))) extern int proc_umask(uint32_t mask, uint32_t *old);

static uint32_t swap(uint32_t mask) {
  uint32_t old = 0xffff;
  if (proc_umask(mask, &old)) old = 0xfffe;
  return old;
}

int main(int argc, char **argv) {
  if (argc > 1) return swap(~0u) == strtoul(argv[1], NULL, 8) ? 0 : 3;
  int status = 0;
  if (swap(~0u) != 022) return printf("it starts with %o\n", (unsigned)swap(~0u)), 1;
  if (swap(077) != 022 || swap(~0u) != 077) return printf("it was not set\n"), 1;
  if (fork() == 0) {
    if (swap(027) != 077) _exit(4);
    execl("/code/main.wasm", argv[0], "27", (char *)NULL);
    _exit(5);
  }
  wait(&status);
  if (status) return printf("child: %x\n", status), 1;
  if (swap(~0u) != 077) return printf("the child changed it\n"), 1;
  printf("ok");
  return 0;
}
