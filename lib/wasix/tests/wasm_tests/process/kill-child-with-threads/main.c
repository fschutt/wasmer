//#BuildEnv: WASIXCC_WASM_EXCEPTIONS=no
//#ExpectedStdout: ok

// A child of a fork that has two threads and is killed: its parent is told that a signal
// ended it, whichever of the threads ends first. One closes the files of the process, the
// other must not say "ended with 0" meanwhile. A program that the child has started goes on.
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#define CHILDREN 24
// The closing of the files takes a moment then, in which the other thread ends.
#define FILES 4000

static int computes;

static void *go_on(void *unused) {
  (void)unused;
  for (volatile unsigned long i = 0;; i++)
    if (!computes) usleep(1000);
}

int main(void) {
  int bad = 0;
  for (int i = 0; i < FILES; i++)
    if (dup(0) < 0) return 2;
  for (computes = 0; computes < 2; computes++) {
    pid_t child[CHILDREN];
    for (int i = 0; i < CHILDREN; i++) {
      if (!(child[i] = fork())) {
        pthread_t thread;
        if (pthread_create(&thread, NULL, go_on, NULL)) _exit(3);
        go_on(NULL);
      }
    }
    usleep(500000);
    for (int i = 0; i < CHILDREN; i++) kill(child[i], SIGKILL);
    for (int i = 0; i < CHILDREN; i++) {
      int status = 0;
      pid_t ended = waitpid(child[i], &status, 0);
      if (ended != child[i] || !WIFSIGNALED(status) || WTERMSIG(status) != SIGKILL)
        bad++, printf("child %d, computes %d: waitpid %d, status %x\n", i, computes, (int)ended, status);
    }
  }
  computes = 0;
  for (int i = 0; i < 8; i++) {
    int left[2], status = 0;
    if (pipe(left)) return 4;
    pid_t child = fork();
    if (!child) {
      if (!fork()) {
        close(left[0]);
        usleep(900000);
        _exit(write(left[1], "x", 1) != 1);
      }
      close(left[1]);
      pthread_t thread;
      if (pthread_create(&thread, NULL, go_on, NULL)) _exit(3);
      go_on(NULL);
    }
    close(left[1]);
    usleep(300000);
    kill(child, SIGKILL);
    waitpid(child, &status, 0);
    char byte;
    if (!WIFSIGNALED(status) || read(left[0], &byte, 1) != 1)
      bad++, printf("child %d with a child: status %x, its child is gone\n", i, status);
    close(left[0]);
  }
  if (bad) return 1;
  printf("ok");
  return 0;
}
