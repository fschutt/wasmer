//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: sigchld not delivered
//#SkipEngine:V8:SharedMemoryOps are not supported yet

// A program whose libc does not export __wasix_signal_defaults_safe is not
// sent SIGCHLD. wasix-libc up to v2026-10-02.1 registers its signal callback
// at startup and calls a NULL default handler for a signal the program never
// gave a disposition, so a SIGCHLD pending across fork trapped the parent
// with "uninitialized element".
//
// First the program forks with SIGCHLD at its default disposition (the case
// that trapped), then with a handler installed, which must not run.

#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile sig_atomic_t chld;

static void on_chld(int sig) {
  (void)sig;
  chld++;
}

static int fork_and_reap(int n) {
  for (int i = 0; i < n; i++) {
    pid_t child = fork();
    if (child < 0) {
      perror("fork");
      return -1;
    }
    if (child == 0) {
      _exit(0);
    }
    int status = 0;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status)) {
      printf("fork %d: wrong status %d\n", i, status);
      return -1;
    }
  }
  return 0;
}

int main(void) {
  if (fork_and_reap(5) != 0) {
    return EXIT_FAILURE;
  }

  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = on_chld;
  sa.sa_flags = SA_RESTART;
  if (sigaction(SIGCHLD, &sa, NULL) != 0) {
    perror("sigaction");
    return EXIT_FAILURE;
  }
  if (fork_and_reap(5) != 0) {
    return EXIT_FAILURE;
  }
  for (int k = 0; k < 100 && chld == 0; k++) {
    usleep(1000);
  }
  printf("sigchld %s\n", chld > 0 ? "delivered" : "not delivered");
  return EXIT_SUCCESS;
}
