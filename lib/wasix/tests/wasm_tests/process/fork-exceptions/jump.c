// A fork between setjmp and longjmp, in a program built with wasm exceptions.
// Both processes jump back through the buffer that was set before the fork.

#include <setjmp.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>
#include <wasi/api_wasix.h>

static jmp_buf env;
static volatile pid_t pid = -2;

// wasix-libc declares no fork() in a build with wasm exceptions. This is the
// system call behind it.
static pid_t fork_process(void) {
  fflush(stdout);
  __wasi_pid_t child = -1;
  if (__wasi_proc_fork(__WASI_BOOL_TRUE, &child) != 0) {
    return -1;
  }
  return child;
}

__attribute__((noinline)) static void fork_then_jump(void) {
  pid = fork_process();
  longjmp(env, pid == 0 ? 5 : 6);
}

int main(void) {
  int got = setjmp(env);
  if (got == 0) {
    fork_then_jump();
    return 1;
  }

  if (pid == 0) {
    printf("child jumped with %d\n", got);
    return got == 5 ? 21 : 1;
  }

  int status = 0;
  if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status)) {
    printf("no child to wait for\n");
    return 1;
  }
  printf("parent jumped with %d, child exited with %d\n", got,
         WEXITSTATUS(status));
  return got == 6 && WEXITSTATUS(status) == 21 ? 0 : 1;
}
