//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: forks ok
//#SkipEngine:V8:SharedMemoryOps are not supported yet

// A signal handler must not run while a syscall is rewinding its stack.
// fork and waitpid unwind the guest stack and re-enter the syscall to rewind
// it. That call processed pending signals before it took its saved result:
// the handler ran in asyncify rewind mode and consumed the saved stack, and
// the result reached another syscall. The host panicked with "failed to
// deserialize the rewind result", or the guest trapped.
//
// Each child sends SIGUSR1 to the parent just before it exits, so a signal
// arrives while the parent waits for that child, as SIGCHLD does. The parent
// forks 200 times and checks that its handler ran, so a run in which no
// signal arrived does not pass.

#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile sig_atomic_t handled;

static void on_usr1(int sig) {
  (void)sig;
  handled++;
}

int main(void) {
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = on_usr1;
  sa.sa_flags = SA_RESTART;
  if (sigaction(SIGUSR1, &sa, NULL) != 0) {
    printf("sigaction: %s\n", strerror(errno));
    return EXIT_FAILURE;
  }
  pid_t parent = getpid();

  // A syscall the signal interrupts may return EINTR: it is retried, as a
  // program must when SA_RESTART does not restart it. Child exit codes stay
  // below 64: proc_join of 7.6.0 turns a code above 79 into 79 (fork PR #23).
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
      kill(parent, SIGUSR1);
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

  // a signal sent by the last child arrives at the next syscall
  for (int k = 0; k < 100 && handled == 0; k++) {
    usleep(1000);
  }
  fprintf(stderr, "signals handled: %d of 200\n", (int)handled);
  if (handled == 0) {
    printf("no signal handled: the test did not run\n");
    return EXIT_FAILURE;
  }
  printf("forks ok\n");
  return EXIT_SUCCESS;
}
