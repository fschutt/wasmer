//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
// A child sends its waiting parent a signal: `( kill -USR1 $$ )` in a shell.
// kill(2) names one process. The parent gets the signal while it waits, and no
// child does.
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile sig_atomic_t got;

static void on_usr1(int sig) {
  (void)sig;
  got++;
}

int main(void) {
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = on_usr1;
  sa.sa_flags = SA_RESTART;
  if (sigaction(SIGUSR1, &sa, NULL) != 0) return 1;
  pid_t parent = getpid();
  pid_t child = fork();
  if (child < 0) return 2;
  if (child == 0) {
    usleep(200 * 1000);  // the parent waits by now
    if (kill(parent, SIGUSR1) != 0) _exit(10);
    usleep(200 * 1000);
    _exit(got == 0 ? 0 : 11);  // 11: the signal came to the child
  }
  int status = 0;
  pid_t done;
  do {
    done = waitpid(child, &status, 0);
  } while (done < 0 && errno == EINTR);
  if (done != child || !WIFEXITED(status)) return 3;
  if (WEXITSTATUS(status) != 0) return WEXITSTATUS(status);
  if (got != 1) return 4;
  puts("the waiting parent got the signal, the child did not");
  return 0;
}
