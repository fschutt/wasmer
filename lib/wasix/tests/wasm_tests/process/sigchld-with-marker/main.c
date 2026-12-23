//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: sigchld delivered
//#SkipEngine:V8:SharedMemoryOps are not supported yet

// A program whose libc exports __wasix_signal_defaults_safe is sent SIGCHLD
// when a child exits. A libc with fixed signal dispatch exports the marker;
// this program exports it itself so that the test runs on any wasix-libc.

#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

__attribute__((export_name("__wasix_signal_defaults_safe"))) void
signal_defaults_safe(void) {}

static volatile sig_atomic_t chld;

static void on_chld(int sig) {
  (void)sig;
  chld++;
}

int main(void) {
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = on_chld;
  sa.sa_flags = SA_RESTART;
  if (sigaction(SIGCHLD, &sa, NULL) != 0) {
    perror("sigaction");
    return EXIT_FAILURE;
  }

  for (int i = 0; i < 5; i++) {
    pid_t child = fork();
    if (child < 0) {
      perror("fork");
      return EXIT_FAILURE;
    }
    if (child == 0) {
      _exit(0);
    }
    int status = 0;
    if (waitpid(child, &status, 0) != child || !WIFEXITED(status)) {
      printf("fork %d: wrong status %d\n", i, status);
      return EXIT_FAILURE;
    }
  }

  // the signal is delivered at the next syscall that processes signals
  for (int k = 0; k < 1000 && chld == 0; k++) {
    usleep(1000);
  }
  printf("sigchld %s\n", chld > 0 ? "delivered" : "not delivered");
  return EXIT_SUCCESS;
}
