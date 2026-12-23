//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: ok

// A program that only computes makes no call in which it would see a signal. A signal
// that ends it ends it all the same: `timeout 60 ./test` with a test that turns for
// ever, kill -9, and alarm() without a handler. A handler still needs a call.
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int bad;

static void turn(void) {
  for (volatile unsigned long i = 0;; i++)
    ;
}

static void *turn_thread(void *unused) {
  (void)unused;
  turn();
  return NULL;
}

static void ends_by(const char *what, pid_t child, int sig, int want) {
  int status = 0;
  time_t start = time(NULL);
  if (sig) {
    usleep(200000);
    kill(child, sig);
  }
  waitpid(child, &status, 0);
  if (!WIFSIGNALED(status) || WTERMSIG(status) != want)
    bad++, printf("%s: status %x\n", what, status);
  if (time(NULL) - start > 20) bad++, printf("%s: late\n", what);
}

int main(int argc, char **argv) {
  if (argc > 1) return 1;
  pid_t child;
  if (!(child = fork())) turn();
  ends_by("SIGTERM", child, SIGTERM, SIGTERM);
  if (!(child = fork())) turn();
  ends_by("SIGKILL", child, SIGKILL, SIGKILL);
  if (!(child = fork())) {
    alarm(1);
    turn();
  }
  ends_by("alarm", child, 0, SIGALRM);
  if (!(child = fork())) {
    pthread_t thread;
    pthread_create(&thread, NULL, turn_thread, NULL);
    turn();
  }
  ends_by("two threads", child, SIGKILL, SIGKILL);
  // the end of main ends a thread that turns
  if (!(child = fork())) {
    pthread_t thread;
    pthread_create(&thread, NULL, turn_thread, NULL);
    usleep(100000);
    exit(7);
  }
  int status = 0;
  waitpid(child, &status, 0);
  if (!WIFEXITED(status) || WEXITSTATUS(status) != 7) bad++, printf("exit with a thread: status %x\n", status);
  // a child of a fork that crashes has not ended well
  if (!(child = fork())) __builtin_trap();
  waitpid(child, &status, 0);
  if (status == 0) bad++, printf("a trap: status %x\n", status);
  if (bad) return 1;
  printf("ok");
  return 0;
}
