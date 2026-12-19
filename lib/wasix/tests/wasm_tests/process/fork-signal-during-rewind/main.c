//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: forks ok
//#SkipEngine:V8:SharedMemoryOps are not supported yet

// A signal handler must not run while a fork is rewinding its stack.
// An interval timer raises SIGALRM every millisecond while the program
// forks 200 times. A fork re-enters proc_fork to rewind the guest stack,
// and that call processed pending signals before it took its saved result.
// The handler then ran in asyncify rewind mode and consumed the saved
// stack, and the result reached another syscall: the host panicked with
// "failed to deserialize the rewind result", or the guest trapped.

#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile sig_atomic_t ticks;

static void on_alarm(int sig) {
  (void)sig;
  ticks++;
}

int main(void) {
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = on_alarm;
  sa.sa_flags = SA_RESTART;
  if (sigaction(SIGALRM, &sa, NULL) != 0) {
    perror("sigaction");
    return EXIT_FAILURE;
  }
  struct itimerval every_ms = {{0, 1000}, {0, 1000}};
  if (setitimer(ITIMER_REAL, &every_ms, NULL) != 0) {
    perror("setitimer");
    return EXIT_FAILURE;
  }

  for (int i = 0; i < 200; i++) {
    pid_t child = fork();
    if (child < 0) {
      perror("fork");
      return EXIT_FAILURE;
    }
    if (child == 0) {
      _exit(i & 0x7f);
    }
    int status = 0;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status) ||
        WEXITSTATUS(status) != (i & 0x7f)) {
      printf("fork %d: wrong status %d\n", i, status);
      return EXIT_FAILURE;
    }
  }

  struct itimerval off;
  memset(&off, 0, sizeof off);
  setitimer(ITIMER_REAL, &off, NULL);
  fprintf(stderr, "alarms handled: %d\n", (int)ticks);
  printf("forks ok\n");
  return EXIT_SUCCESS;
}
