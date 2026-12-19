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

#include <errno.h>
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
    printf("sigaction: %s\n", strerror(errno));
    return EXIT_FAILURE;
  }
  struct itimerval every_ms = {{0, 1000}, {0, 1000}};
  if (setitimer(ITIMER_REAL, &every_ms, NULL) != 0) {
    printf("setitimer: %s\n", strerror(errno));
    return EXIT_FAILURE;
  }

  // A syscall the alarm interrupts may return EINTR: it is retried, as a
  // program must when SA_RESTART does not restart it. Child exit codes stay
  // below 64: proc_join of 7.6.0 turns a code above 79 into 79 (fork PR #23),
  // and this test is about signals during the fork rewind.
  for (int i = 0; i < 200; i++) {
    int code = i % 64;
    pid_t child;
    do {
      child = fork();
    } while (child < 0 && errno == EINTR);
    if (child < 0) {
      printf("fork %d: %s\n", i, strerror(errno));
      return EXIT_FAILURE;
    }
    if (child == 0) {
      _exit(code);
    }
    int status = 0;
    pid_t reaped;
    do {
      reaped = waitpid(child, &status, 0);
    } while (reaped < 0 && errno == EINTR);
    if (reaped != child || !WIFEXITED(status) ||
        WEXITSTATUS(status) != code) {
      printf("fork %d: fork gave %d, waitpid returned %d (%s), status %d\n", i,
             (int)child, (int)reaped, reaped < 0 ? strerror(errno) : "-",
             status);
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
