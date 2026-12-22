//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
// A signal after exec is for the new program. The old one, which had a handler
// of its own, is gone: `bash ./script.sh` started from a shell, and a child of
// the script that sends it SIGUSR1.
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile sig_atomic_t got;

static void old_handler(int sig) {
  (void)sig;
  _exit(20);  // the program before exec took the signal
}

static void new_handler(int sig) {
  (void)sig;
  got++;
}

static int set(void (*handler)(int)) {
  struct sigaction sa;
  memset(&sa, 0, sizeof sa);
  sa.sa_handler = handler;
  sa.sa_flags = SA_RESTART;
  return sigaction(SIGUSR1, &sa, NULL);
}

static int wait_for(pid_t child) {
  int status = 0;
  pid_t done;
  do {
    done = waitpid(child, &status, 0);
  } while (done < 0 && errno == EINTR);
  if (done != child || !WIFEXITED(status)) return 30;
  return WEXITSTATUS(status);
}

int main(int argc, char** argv) {
  if (argc > 1) {
    if (set(new_handler) != 0) return 1;
    pid_t self = getpid();
    pid_t child = fork();
    if (child < 0) return 2;
    if (child == 0) {
      usleep(200 * 1000);
      _exit(kill(self, SIGUSR1) == 0 ? 0 : 3);
    }
    int code = wait_for(child);
    if (code != 0) return code;
    return got == 1 ? 0 : 4;
  }
  if (set(old_handler) != 0) return 5;
  pid_t child = fork();
  if (child < 0) return 6;
  if (child == 0) {
    char* args[] = {argv[0], "new", NULL};
    execv(argv[0], args);
    _exit(7);
  }
  int code = wait_for(child);
  if (code != 0) return code;
  puts("the new program got the signal");
  return 0;
}
